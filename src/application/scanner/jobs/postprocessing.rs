use super::local_metadata::{LocalMetadataWorkerHandle, build_local_metadata_enricher};
use super::*;

#[derive(Clone, Copy)]
enum QueuedFileChangeKind {
    ExternalSubtitle,
    MediaInfo,
    Danmaku,
    MetadataSidecar,
}

enum QueuedFileChangeStep {
    Applied(bool),
    Cancelled,
}

struct ScanPostprocessingOptions {
    defer_local_metadata_worker: bool,
    uses_local_metadata_outbox: bool,
    created_items: usize,
    probe: Option<MediaProbeService>,
    metadata: Option<MetadataReidentifyService>,
    thumbnails: Option<ThumbnailService>,
}

/// Idle scan rounds back off instead of polling the database every 50 ms: the first idle round
/// still reacts quickly, later ones reach a one-second cadence while another worker drains its
/// outbox. Progress on any round resets the schedule.
const SCAN_IDLE_BATCH_BACKOFF_MS: [u64; 3] = [250, 500, 1_000];

fn scan_idle_batch_backoff(consecutive_idle_rounds: usize) -> std::time::Duration {
    let index = consecutive_idle_rounds.min(SCAN_IDLE_BATCH_BACKOFF_MS.len() - 1);
    std::time::Duration::from_millis(SCAN_IDLE_BATCH_BACKOFF_MS[index])
}

/// Incremental scans run on watcher events, so only a large batch is worth a full statistics pass.
const INCREMENTAL_STATISTICS_REFRESH_MIN_CREATED_ITEMS: usize = 500;

/// Maximum number of per-item Emby `library.new` notifications emitted for a single scan job.
/// Larger batches (e.g. initial bulk imports) fall back to a single summary `library.new` event.
const MAX_PER_ITEM_MEDIA_ADDED_NOTIFICATIONS: usize = 50;

const MAX_CHANGED_LOCAL_IMAGE_BYTES: u64 = 128 * 1024 * 1024;

fn safe_local_item_path(root: &str, relative_path: &str) -> (Option<String>, Option<String>) {
    let root = root.trim();
    let relative = relative_path.trim();
    if root.is_empty() || relative.is_empty() {
        return (None, None);
    }
    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return (None, None);
    }
    let path = Path::new(root).join(relative_path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    (path.to_str().map(str::to_owned), file_name)
}

fn media_added_item_provider_ids(
    item: &crate::storage::StoredRecentLibraryAddedItem,
) -> Option<serde_json::Map<String, Value>> {
    let mut provider_ids = crate::application::metadata::parse_normalized_provider_ids_json(
        item.provider_ids_json.as_deref(),
    );
    if provider_ids.is_empty() && item.item_type == "EPISODE" {
        provider_ids = crate::application::metadata::parse_normalized_provider_ids_json(
            item.series_provider_ids_json.as_deref(),
        );
    }
    (!provider_ids.is_empty()).then(|| {
        provider_ids
            .into_iter()
            .map(|(key, value)| (key, json!(value)))
            .collect()
    })
}

fn media_added_item_series_provider_ids(
    item: &crate::storage::StoredRecentLibraryAddedItem,
) -> Option<serde_json::Map<String, Value>> {
    let provider_ids = crate::application::metadata::parse_normalized_provider_ids_json(
        item.series_provider_ids_json.as_deref(),
    );
    (!provider_ids.is_empty()).then(|| {
        provider_ids
            .into_iter()
            .map(|(key, value)| (key, json!(value)))
            .collect()
    })
}

fn media_added_item_quality_summary(
    item: &crate::storage::StoredRecentLibraryAddedItem,
) -> Option<String> {
    let relative = item.relative_path.as_deref()?;
    let file_name = Path::new(relative)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(relative);
    crate::application::notification_template::extract_quality_summary_from_filename(file_name)
}

fn non_empty_bounded_text(value: Option<&str>) -> Option<String> {
    let text = value.map(crate::application::notification_template::bounded_display_text)?;
    (!text.is_empty()).then_some(text)
}

fn media_info_sidecar_source_stem(path: &Path) -> Option<&str> {
    let extension = path.extension()?.to_str()?;
    if !extension.eq_ignore_ascii_case("json") {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let suffix = "-mediainfo";
    let boundary = stem.len().checked_sub(suffix.len())?;
    let (source_stem, sidecar_suffix) = (stem.get(..boundary)?, stem.get(boundary..)?);
    if source_stem.is_empty() || !sidecar_suffix.eq_ignore_ascii_case(suffix) {
        return None;
    }
    Some(source_stem)
}

fn classify_queued_file_change_kind(path: &Path) -> Option<QueuedFileChangeKind> {
    if crate::application::probe::is_external_subtitle_path(path) {
        return Some(QueuedFileChangeKind::ExternalSubtitle);
    }
    if media_info_sidecar_source_stem(path).is_some() {
        return Some(QueuedFileChangeKind::MediaInfo);
    }
    let extension = path.extension().and_then(|extension| extension.to_str())?;
    if extension.eq_ignore_ascii_case("xml") {
        return Some(QueuedFileChangeKind::Danmaku);
    }
    if matches!(
        extension.to_ascii_lowercase().as_str(),
        "nfo" | "jpg" | "jpeg" | "png" | "webp" | "edl"
    ) {
        return Some(QueuedFileChangeKind::MetadataSidecar);
    }
    None
}

fn clone_scan_local_metadata_source(
    source: &StoredScanLocalMetadataSource,
) -> StoredScanLocalMetadataSource {
    StoredScanLocalMetadataSource {
        source_id: source.source_id.clone(),
        item_id: source.item_id.clone(),
        item_type: source.item_type.clone(),
        probe_status: source.probe_status.clone(),
        series_id: source.series_id.clone(),
        season_id: source.season_id.clone(),
        season_number: source.season_number,
        root_path: source.root_path.clone(),
        relative_path: source.relative_path.clone(),
    }
}

fn clone_scan_local_metadata_sources(
    sources: &[StoredScanLocalMetadataSource],
) -> Vec<StoredScanLocalMetadataSource> {
    sources
        .iter()
        .map(clone_scan_local_metadata_source)
        .collect()
}

struct IndexedDirectoryMediaSources {
    sources: Vec<crate::storage::StoredMediaSourcePath>,
    by_stem_exact: HashMap<String, Vec<usize>>,
    by_danmaku_path: HashMap<PathBuf, Vec<usize>>,
}

impl IndexedDirectoryMediaSources {
    fn from_sources(sources: Vec<crate::storage::StoredMediaSourcePath>) -> Self {
        let mut by_stem_exact: HashMap<String, Vec<usize>> = HashMap::with_capacity(sources.len());
        let mut by_danmaku_path: HashMap<PathBuf, Vec<usize>> =
            HashMap::with_capacity(sources.len());
        for (index, source) in sources.iter().enumerate() {
            let relative = Path::new(&source.relative_path);
            if let Some(stem) = relative.file_stem().and_then(|value| value.to_str()) {
                by_stem_exact
                    .entry(stem.to_owned())
                    .or_default()
                    .push(index);
            }
            if let Ok(danmaku_path) = crate::application::danmaku::danmaku_sidecar_path(relative) {
                by_danmaku_path.entry(danmaku_path).or_default().push(index);
            }
        }
        Self {
            sources,
            by_stem_exact,
            by_danmaku_path,
        }
    }

    fn sources_for_subtitle_stem(
        &self,
        subtitle_stem: &str,
    ) -> Vec<&crate::storage::StoredMediaSourcePath> {
        let mut matched_indices = Vec::new();
        let mut candidate = subtitle_stem;
        loop {
            if let Some(indices) = self.by_stem_exact.get(candidate) {
                matched_indices.extend_from_slice(indices);
            }
            let Some((prefix, _)) = candidate.rsplit_once('.') else {
                break;
            };
            candidate = prefix;
        }
        if matched_indices.len() > 1 {
            matched_indices.sort_unstable();
            matched_indices.dedup();
        }
        matched_indices
            .into_iter()
            .filter_map(|index| self.sources.get(index))
            .collect()
    }

    fn sources_for_exact_stem(&self, stem: &str) -> Vec<&crate::storage::StoredMediaSourcePath> {
        self.by_stem_exact
            .get(stem)
            .map(|indices| {
                indices
                    .iter()
                    .filter_map(|index| self.sources.get(*index))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn sources_for_danmaku_path(
        &self,
        sidecar_relative_path: &Path,
    ) -> Vec<&crate::storage::StoredMediaSourcePath> {
        self.by_danmaku_path
            .get(sidecar_relative_path)
            .map(|indices| {
                indices
                    .iter()
                    .filter_map(|index| self.sources.get(*index))
                    .collect()
            })
            .unwrap_or_default()
    }
}

const MAX_CACHED_FILE_CHANGE_DIRECTORIES: usize = 256;

struct GroupLocalMetadataSources {
    sources: Arc<Vec<StoredScanLocalMetadataSource>>,
    by_stem_lower: HashMap<String, Vec<usize>>,
}

impl GroupLocalMetadataSources {
    fn from_sources(sources: Vec<StoredScanLocalMetadataSource>) -> Self {
        let mut by_stem_lower: HashMap<String, Vec<usize>> = HashMap::with_capacity(sources.len());
        for (index, source) in sources.iter().enumerate() {
            if let Some(stem) = Path::new(&source.relative_path)
                .file_stem()
                .and_then(|value| value.to_str())
            {
                by_stem_lower
                    .entry(stem.to_ascii_lowercase())
                    .or_default()
                    .push(index);
            }
        }
        Self {
            sources: Arc::new(sources),
            by_stem_lower,
        }
    }

    fn clone_sources_for_nfo(&self, sidecar_path: &Path) -> Vec<StoredScanLocalMetadataSource> {
        let file_name_lower = sidecar_path
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(
            file_name_lower.as_deref(),
            Some("movie.nfo" | "tvshow.nfo" | "season.nfo")
        ) {
            return clone_scan_local_metadata_sources(&self.sources);
        }
        if let Some(stem) = sidecar_path.file_stem().and_then(|value| value.to_str())
            && let Some(indices) = self.by_stem_lower.get(&stem.to_ascii_lowercase())
        {
            return indices
                .iter()
                .filter_map(|index| self.sources.get(*index))
                .map(clone_scan_local_metadata_source)
                .collect();
        }
        clone_scan_local_metadata_sources(&self.sources)
    }
}

fn is_extrafanart_image_relative_path(relative_path: &Path) -> bool {
    let is_image = relative_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp"
            )
        });
    is_image
        && relative_path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("extrafanart"))
}

#[derive(Default)]
struct SidecarCanonicalPathCache {
    roots: HashMap<PathBuf, Option<PathBuf>>,
    parents: HashMap<(PathBuf, PathBuf), Option<PathBuf>>,
}

impl SidecarCanonicalPathCache {
    async fn canonical_root(&mut self, root_path: &Path) -> Option<PathBuf> {
        if let Some(cached) = self.roots.get(root_path) {
            return cached.clone();
        }
        let resolved = tokio::fs::canonicalize(root_path).await.ok();
        self.roots.insert(root_path.to_owned(), resolved.clone());
        resolved
    }

    async fn canonical_parent(
        &mut self,
        canonical_root: &Path,
        parent_relative: &Path,
    ) -> Option<PathBuf> {
        if parent_relative.as_os_str().is_empty() {
            return Some(canonical_root.to_owned());
        }
        let key = (canonical_root.to_owned(), parent_relative.to_owned());
        if let Some(cached) = self.parents.get(&key) {
            return cached.clone();
        }
        let resolved = tokio::fs::canonicalize(canonical_root.join(parent_relative))
            .await
            .ok()
            .filter(|parent| parent.starts_with(canonical_root));
        self.parents.insert(key, resolved.clone());
        resolved
    }

    async fn safe_changed_sidecar_path(
        &mut self,
        root_path: &Path,
        relative_path: &Path,
        max_bytes: u64,
    ) -> Option<PathBuf> {
        if relative_path.is_absolute()
            || relative_path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return None;
        }
        let file_name = relative_path.file_name()?;
        let canonical_root = self.canonical_root(root_path).await?;
        let parent_relative = relative_path.parent().unwrap_or(Path::new(""));
        let canonical_parent = self
            .canonical_parent(&canonical_root, parent_relative)
            .await?;
        let candidate = canonical_parent.join(file_name);
        let metadata = tokio::fs::symlink_metadata(&candidate).await.ok()?;
        if metadata.file_type().is_symlink() {
            let resolved = tokio::fs::canonicalize(&candidate).await.ok()?;
            if !resolved.starts_with(&canonical_root) {
                return None;
            }
            return tokio::fs::metadata(&resolved)
                .await
                .ok()
                .filter(|target| target.is_file() && target.len() <= max_bytes)
                .map(|_| resolved);
        }
        (metadata.is_file() && metadata.len() <= max_bytes).then_some(candidate)
    }
}

impl ScanJobService {
    pub async fn run_to_completion(
        &self,
        job_id: &str,
        batch_size: usize,
        probe: Option<MediaProbeService>,
    ) -> Result<(), ScanJobError> {
        self.run_to_completion_with_metadata_and_thumbnails(job_id, batch_size, probe, None, None)
            .await
    }

    pub async fn run_to_completion_with_metadata(
        &self,
        job_id: &str,
        batch_size: usize,
        probe: Option<MediaProbeService>,
        metadata: Option<MetadataReidentifyService>,
    ) -> Result<(), ScanJobError> {
        self.run_to_completion_with_metadata_and_thumbnails(
            job_id, batch_size, probe, metadata, None,
        )
        .await
    }

    pub async fn run_to_completion_with_metadata_and_thumbnails(
        &self,
        job_id: &str,
        batch_size: usize,
        probe: Option<MediaProbeService>,
        metadata: Option<MetadataReidentifyService>,
        thumbnails: Option<ThumbnailService>,
    ) -> Result<(), ScanJobError> {
        if batch_size == 0 {
            return Err(ScanJobError::InvalidBatchSize);
        }
        let Some(job) = self.database.find_scan_job(job_id).await? else {
            // Library deletion cascades queued jobs. A stale worker wakeup after that
            // cascade has nothing left to run and should finish quietly.
            return Ok(());
        };
        let Some(_run_guard) = self.track_scan_job_run(job_id, &job.library_id) else {
            self.cancel_running_job(job_id).await?;
            return Ok(());
        };
        let full_scan_permit = if job.job_type == "RECONCILE_LIBRARY" {
            Some(
                Arc::clone(&self.full_scan_queue)
                    .acquire_owned()
                    .await
                    .map_err(|_| ScanJobError::ScanLockClosed)?,
            )
        } else {
            None
        };
        let result = Box::pin(self.run_to_completion_with_metadata_and_thumbnails_inner(
            job_id,
            batch_size,
            probe,
            metadata,
            thumbnails,
            full_scan_permit,
        ))
        .await;
        if result.is_err() {
            match self.database.fail_scan_job_postprocessing(job_id).await {
                Ok(true) => {
                    self.record_event(
                        job_id,
                        "ERROR",
                        "POSTPROCESSING_FAILED",
                        "扫描后处理未完成，可在条件恢复后重试",
                        "{}",
                    )
                    .await;
                }
                Ok(false) => {}
                Err(error) => {
                    self.flush_home_after_scan_terminal().await;
                    return Err(error.into());
                }
            }
            self.flush_home_after_scan_terminal().await;
        }
        result
    }

    pub(in crate::application::scanner) async fn verify_manifest_postprocessing_target_roots(
        &self,
        job_id: &str,
    ) -> Result<(), ScanJobError> {
        let Some(manifest) = self
            .database
            .get_scan_manifest_postprocessing_state_by_job(job_id)
            .await?
        else {
            return Ok(());
        };
        if !matches!(manifest.workflow_version, 2 | 3) || manifest.discovery_format_version != 3 {
            return Ok(());
        }
        for root in manifest.roots {
            if !root.has_positive_rows {
                continue;
            }
            let root_path = PathBuf::from(&root.canonical_path);
            let root_matches = manifest_root_matches_identity(
                root_path.clone(),
                root.expected_device,
                root.expected_inode,
            )
            .await;
            if !root_matches {
                self.database
                    .mark_scan_manifest_root_unavailable(
                        &manifest.manifest_id,
                        &root.library_root_id,
                    )
                    .await?;
                self.record_event(
                    job_id,
                    "WARN",
                    "POSTPROCESSING_TARGET_ROOT_UNAVAILABLE",
                    "后处理目标根目录身份发生变化，已保留目标供恢复后重试",
                    "{}",
                )
                .await;
                return Err(ScannerError::RootIdentityChanged(root_path).into());
            }
            self.database
                .update_library_root_availability(&root.library_root_id, true)
                .await?;
        }
        Ok(())
    }

    async fn has_webhook_subscribers(&self, event_type: WebhookEventType) -> bool {
        let Some(webhooks) = self.webhooks.as_ref() else {
            return false;
        };
        webhooks.has_subscribers(event_type.as_str()).await
    }

    pub(in crate::application::scanner) async fn publish_webhook_event(
        &self,
        job: &StoredScanJob,
        event_type: WebhookEventType,
        error_code: Option<&str>,
    ) {
        if !self.has_webhook_subscribers(event_type).await {
            return;
        }
        self.publish_webhook_event_with_data(job, event_type, error_code, Value::Null)
            .await;
    }

    async fn publish_media_added_event(&self, job: &StoredScanJob, added_count: usize) {
        if added_count == 0 {
            return;
        }
        let Some(webhooks) = self.webhooks.as_ref() else {
            return;
        };
        let event_name = WebhookEventType::MediaAdded.as_str();
        if !webhooks.has_subscribers(event_name).await {
            return;
        }
        let since = job.started_at.unwrap_or(job.created_at).saturating_sub(1);
        let has_emby = webhooks.has_emby_subscribers(event_name).await;
        let query_limit = if has_emby {
            i64::try_from(MAX_PER_ITEM_MEDIA_ADDED_NOTIFICATIONS.saturating_add(1)).unwrap_or(51)
        } else {
            10
        };
        let mut added_items = self
            .database
            .list_recent_library_added_items(&job.library_id, since, query_limit)
            .await
            .unwrap_or_default();
        let public_base_url = webhooks.public_base_url().await;
        let sample_titles = added_items
            .iter()
            .filter_map(|item| item.display_label.clone())
            .take(10)
            .collect::<Vec<_>>();
        let mut summary_extra = json!({ "addedCount": added_count });
        if let Some(object) = summary_extra.as_object_mut() {
            if !sample_titles.is_empty() {
                object.insert("sampleTitles".to_owned(), json!(sample_titles));
            }
            if added_count == 1
                && let Some(item) = added_items.first()
            {
                object.insert("itemId".to_owned(), json!(item.item_id));
                object.insert("itemType".to_owned(), json!(item.item_type));
                object.insert("itemName".to_owned(), json!(item.title));
                object.insert("itemTitle".to_owned(), json!(item.title));
                if let Some(year) = item.production_year.filter(|value| *value > 0) {
                    object.insert("productionYear".to_owned(), json!(year));
                }
                if let Some(overview) = non_empty_bounded_text(item.overview.as_deref()) {
                    object.insert("overview".to_owned(), json!(overview));
                }
                if let Some(rating) = item
                    .rating
                    .filter(|value| value.is_finite() && *value > 0.0)
                {
                    object.insert("rating".to_owned(), json!(rating));
                }
                if let Some(series_id) = item.series_id.as_deref() {
                    object.insert("seriesId".to_owned(), json!(series_id));
                }
                if let Some(series_title) = non_empty_bounded_text(item.series_title.as_deref()) {
                    object.insert("seriesTitle".to_owned(), json!(series_title));
                }
                if let Some(provider_ids) = media_added_item_provider_ids(item) {
                    object.insert("providerIds".to_owned(), Value::Object(provider_ids));
                }
                if let Some(series_provider_ids) = media_added_item_series_provider_ids(item) {
                    object.insert(
                        "seriesProviderIds".to_owned(),
                        Value::Object(series_provider_ids),
                    );
                }
                if let Some(quality) = media_added_item_quality_summary(item) {
                    object.insert("qualitySummary".to_owned(), json!(quality));
                }
                if let Some(season_number) = item.season_number.filter(|value| *value >= 0) {
                    object.insert("seasonNumber".to_owned(), json!(season_number));
                }
                if let Some(episode_number) = item.episode_number.filter(|value| *value > 0) {
                    object.insert("episodeNumber".to_owned(), json!(episode_number));
                }
                if let Some(container) = non_empty_bounded_text(item.container.as_deref()) {
                    object.insert("container".to_owned(), json!(container));
                }
                if let Some(size) = item.size.filter(|value| *value >= 0) {
                    object.insert("size".to_owned(), json!(size));
                }
                if let Some(bitrate) = item.bitrate.filter(|value| *value >= 0) {
                    object.insert("bitrate".to_owned(), json!(bitrate));
                }
                let (image_url, detail_url) =
                    crate::application::webhooks::resolve_notification_media_urls(
                        &self.database,
                        public_base_url.as_deref(),
                        &item.item_id,
                        item.series_id.as_deref(),
                        &item.item_id,
                    )
                    .await;
                if let Some(image_url) = image_url {
                    object.insert("imageUrl".to_owned(), json!(image_url));
                }
                if let Some(detail_url) = detail_url {
                    object.insert("detailUrl".to_owned(), json!(detail_url));
                }
            } else if added_count > 1
                && added_items.len() == added_count
                && let Some(first) = added_items.first()
                && let Some(first_series_id) = first.series_id.as_deref()
                && added_items
                    .iter()
                    .all(|item| item.series_id.as_deref() == Some(first_series_id))
            {
                object.insert("itemType".to_owned(), json!("EPISODE"));
                object.insert("seriesId".to_owned(), json!(first_series_id));
                if let Some(series_title) = non_empty_bounded_text(first.series_title.as_deref()) {
                    object.insert("seriesTitle".to_owned(), json!(series_title));
                }
                if let Some(provider_ids) = media_added_item_provider_ids(first) {
                    object.insert("providerIds".to_owned(), Value::Object(provider_ids));
                }
                if let Some(series_provider_ids) = media_added_item_series_provider_ids(first) {
                    object.insert(
                        "seriesProviderIds".to_owned(),
                        Value::Object(series_provider_ids),
                    );
                }
                if let Some(quality) = media_added_item_quality_summary(first) {
                    object.insert("qualitySummary".to_owned(), json!(quality));
                }
                if let Some(year) = first.production_year.filter(|value| *value > 0) {
                    object.insert("productionYear".to_owned(), json!(year));
                }
                if let Some(rating) = first
                    .rating
                    .filter(|value| value.is_finite() && *value > 0.0)
                {
                    object.insert("rating".to_owned(), json!(rating));
                }
                if let Some(overview) = non_empty_bounded_text(first.overview.as_deref()) {
                    object.insert("overview".to_owned(), json!(overview));
                }
                let episode_labels: Vec<String> = added_items
                    .iter()
                    .filter_map(|item| match (item.season_number, item.episode_number) {
                        (Some(season), Some(episode)) if season >= 0 && episode > 0 => {
                            Some(format!("S{season:02}E{episode:02}"))
                        }
                        _ => None,
                    })
                    .collect();
                if !episode_labels.is_empty() {
                    object.insert("episodeLabels".to_owned(), json!(episode_labels));
                }
                let (image_url, detail_url) =
                    crate::application::webhooks::resolve_notification_media_urls(
                        &self.database,
                        public_base_url.as_deref(),
                        first_series_id,
                        Some(first_series_id),
                        first_series_id,
                    )
                    .await;
                if let Some(image_url) = image_url {
                    object.insert("imageUrl".to_owned(), json!(image_url));
                }
                if let Some(detail_url) = detail_url {
                    object.insert("detailUrl".to_owned(), json!(detail_url));
                }
            }
        }

        if !has_emby
            || added_items.is_empty()
            || added_items.len() > MAX_PER_ITEM_MEDIA_ADDED_NOTIFICATIONS
        {
            self.publish_webhook_event_with_data(
                job,
                WebhookEventType::MediaAdded,
                None,
                summary_extra,
            )
            .await;
            return;
        }

        if webhooks.has_non_emby_subscribers(event_name).await {
            self.publish_webhook_event_with_data_to_audience(
                job,
                WebhookEventType::MediaAdded,
                None,
                summary_extra,
                crate::application::webhooks::WebhookDeliveryAudience::NonEmbyOnly,
            )
            .await;
        }

        // Emit oldest-to-newest so multi-episode additions arrive in natural order.
        added_items.reverse();
        let occurred_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or(0);
        let library_name = self
            .database
            .find_library(&job.library_id)
            .await
            .ok()
            .flatten()
            .map(|library| library.name);
        let server_name = self
            .database
            .server_name()
            .await
            .ok()
            .flatten()
            .filter(|name| !name.trim().is_empty());
        let duration_seconds = job
            .started_at
            .map(|started_at| occurred_at.saturating_sub(started_at));

        for item in added_items {
            let (item_path, file_name) = match (
                item.root_canonical_path.as_deref(),
                item.relative_path.as_deref(),
            ) {
                (Some(root), Some(relative_path)) => safe_local_item_path(root, relative_path),
                _ => (None, None),
            };
            let provider_ids = media_added_item_provider_ids(&item);
            let (image_url, detail_url) =
                crate::application::webhooks::resolve_notification_media_urls(
                    &self.database,
                    public_base_url.as_deref(),
                    &item.item_id,
                    item.series_id.as_deref(),
                    &item.item_id,
                )
                .await;
            let mut data = json!({
                "jobId": job.id,
                "libraryId": job.library_id,
                "libraryName": library_name,
                "serverName": server_name,
                "jobType": job.job_type,
                "status": job.status,
                "processedCount": job.processed_count,
                "totalCount": job.total_count,
                "durationSeconds": duration_seconds,
                "addedCount": 1,
                "itemId": item.item_id,
                "itemType": item.item_type,
                "itemName": item.title,
                "itemTitle": item.title,
            });
            if let Some(object) = data.as_object_mut() {
                if let Some(label) = item.display_label.as_deref() {
                    object.insert("sampleTitles".to_owned(), json!([label]));
                }
                if let Some(year) = item.production_year.filter(|value| *value > 0) {
                    object.insert("productionYear".to_owned(), json!(year));
                }
                if let Some(overview) = non_empty_bounded_text(item.overview.as_deref()) {
                    object.insert("overview".to_owned(), json!(overview));
                }
                if let Some(rating) = item
                    .rating
                    .filter(|value| value.is_finite() && *value > 0.0)
                {
                    object.insert("rating".to_owned(), json!(rating));
                }
                if let Some(runtime_ticks) = item.runtime_ticks.filter(|value| *value >= 0) {
                    object.insert("runtimeTicks".to_owned(), json!(runtime_ticks));
                }
                if let Some(provider_ids) = provider_ids {
                    object.insert("providerIds".to_owned(), Value::Object(provider_ids));
                }
                if let Some(series_provider_ids) = media_added_item_series_provider_ids(&item) {
                    object.insert(
                        "seriesProviderIds".to_owned(),
                        Value::Object(series_provider_ids),
                    );
                }
                if let Some(quality) = media_added_item_quality_summary(&item) {
                    object.insert("qualitySummary".to_owned(), json!(quality));
                }
                if let Some(series_id) = item.series_id.as_deref() {
                    object.insert("seriesId".to_owned(), json!(series_id));
                }
                if let Some(series_title) = non_empty_bounded_text(item.series_title.as_deref()) {
                    object.insert("seriesTitle".to_owned(), json!(series_title));
                }
                if let Some(season_id) = item.season_id.as_deref() {
                    object.insert("seasonId".to_owned(), json!(season_id));
                }
                if let Some(season_title) = non_empty_bounded_text(item.season_title.as_deref()) {
                    object.insert("seasonTitle".to_owned(), json!(season_title));
                }
                if let Some(season_number) = item.season_number.filter(|value| *value >= 0) {
                    object.insert("seasonNumber".to_owned(), json!(season_number));
                }
                if let Some(episode_number) = item.episode_number.filter(|value| *value > 0) {
                    object.insert("episodeNumber".to_owned(), json!(episode_number));
                }
                if let Some(item_path) = item_path {
                    object.insert("itemPath".to_owned(), json!(item_path));
                }
                if let Some(file_name) = file_name {
                    object.insert("fileName".to_owned(), json!(file_name));
                }
                if let Some(container) = non_empty_bounded_text(item.container.as_deref()) {
                    object.insert("container".to_owned(), json!(container));
                }
                if let Some(size) = item.size.filter(|value| *value >= 0) {
                    object.insert("size".to_owned(), json!(size));
                }
                if let Some(bitrate) = item.bitrate.filter(|value| *value >= 0) {
                    object.insert("bitrate".to_owned(), json!(bitrate));
                }
                if let Some(image_url) = image_url {
                    object.insert("imageUrl".to_owned(), json!(image_url));
                }
                if let Some(detail_url) = detail_url {
                    object.insert("detailUrl".to_owned(), json!(detail_url));
                }
            }
            let dedupe_key = format!("scan:{}:{}:item:{}", job.id, event_name, item.item_id);
            let result = webhooks
                .publish_to_audience(
                    WebhookEventType::MediaAdded,
                    &dedupe_key,
                    occurred_at,
                    data,
                    crate::application::webhooks::WebhookDeliveryAudience::EmbyOnly,
                )
                .await;
            if result.is_err() {
                tracing::warn!(
                    job_id = %job.id,
                    item_id = %item.item_id,
                    event_type = event_name,
                    "failed to enqueue per-item media added webhook event"
                );
            }
        }
    }

    pub(in crate::application::scanner) async fn publish_media_removed_event(
        &self,
        job: &StoredScanJob,
        removed_count: usize,
    ) {
        if removed_count == 0
            || !self
                .has_webhook_subscribers(WebhookEventType::MediaRemoved)
                .await
        {
            return;
        }
        let since = job.started_at.unwrap_or(job.created_at).saturating_sub(1);
        let sample_titles = self
            .database
            .list_recent_library_removed_titles(&job.library_id, since, 10)
            .await
            .unwrap_or_default();
        let mut extra = json!({
            "removedCount": removed_count,
            "removedSource": "SCAN",
        });
        if !sample_titles.is_empty()
            && let Some(object) = extra.as_object_mut()
        {
            object.insert("sampleTitles".to_owned(), json!(sample_titles));
        }
        self.publish_webhook_event_with_data(job, WebhookEventType::MediaRemoved, None, extra)
            .await;
    }

    pub(in crate::application::scanner) async fn publish_webhook_event_with_data(
        &self,
        job: &StoredScanJob,
        event_type: WebhookEventType,
        error_code: Option<&str>,
        extra: Value,
    ) {
        self.publish_webhook_event_with_data_to_audience(
            job,
            event_type,
            error_code,
            extra,
            crate::application::webhooks::WebhookDeliveryAudience::All,
        )
        .await;
    }

    async fn publish_webhook_event_with_data_to_audience(
        &self,
        job: &StoredScanJob,
        event_type: WebhookEventType,
        error_code: Option<&str>,
        extra: Value,
        audience: crate::application::webhooks::WebhookDeliveryAudience,
    ) {
        let Some(webhooks) = self.webhooks.as_ref() else {
            return;
        };
        if !webhooks.has_subscribers(event_type.as_str()).await {
            return;
        }
        let occurred_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or(0);
        let dedupe_key = format!("scan:{}:{}", job.id, event_type.as_str());
        let library_name = self
            .database
            .find_library(&job.library_id)
            .await
            .ok()
            .flatten()
            .map(|library| library.name);
        let server_name = self
            .database
            .server_name()
            .await
            .ok()
            .flatten()
            .filter(|name| !name.trim().is_empty());
        let duration_seconds = job
            .started_at
            .map(|started_at| occurred_at.saturating_sub(started_at));
        let mut data = json!({
            "jobId": job.id,
            "libraryId": job.library_id,
            "libraryName": library_name,
            "serverName": server_name,
            "jobType": job.job_type,
            "status": job.status,
            "processedCount": job.processed_count,
            "totalCount": job.total_count,
            "durationSeconds": duration_seconds,
            "errorCode": error_code,
        });
        if let (Value::Object(data), Value::Object(extra)) = (&mut data, extra) {
            data.extend(extra);
        }
        let result = webhooks
            .publish_to_audience(event_type, &dedupe_key, occurred_at, data, audience)
            .await;
        if result.is_err() {
            tracing::warn!(job_id = %job.id, event_type = event_type.as_str(), "failed to enqueue webhook event");
        }
    }

    pub(in crate::application::scanner) async fn run_to_completion_with_metadata_and_thumbnails_inner(
        &self,
        job_id: &str,
        batch_size: usize,
        probe: Option<MediaProbeService>,
        metadata: Option<MetadataReidentifyService>,
        thumbnails: Option<ThumbnailService>,
        full_scan_permit: Option<OwnedSemaphorePermit>,
    ) -> Result<(), ScanJobError> {
        let manifest_workflow_version = self
            .database
            .get_scan_manifest_by_job(job_id)
            .await?
            .filter(|manifest| manifest.discovery_format_version == 3)
            .map(|manifest| manifest.workflow_version);
        let uses_local_metadata_outbox = manifest_workflow_version == Some(3);
        let defer_local_metadata_worker = matches!(manifest_workflow_version, Some(2 | 3));
        if uses_local_metadata_outbox
            && let Err(error) = self.start_local_metadata_outbox_worker().await
        {
            tracing::warn!(job_id, %error, "local metadata outbox worker did not start");
        }
        let scan_permit = self.acquire_scan_lock_for_job(job_id).await?;
        let mut local_metadata_worker =
            (!defer_local_metadata_worker).then(|| self.start_local_metadata_worker(job_id));
        let (report, created_items, scan_permit) = match self
            .run_scan_batches_until_terminal(job_id, batch_size, scan_permit)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                drop(full_scan_permit);
                Self::stop_local_metadata_worker(&mut local_metadata_worker).await;
                return Err(error);
            }
        };
        drop(full_scan_permit);
        if report.status != "COMPLETED" {
            Self::stop_local_metadata_worker(&mut local_metadata_worker).await;
            return Ok(());
        }
        drop(scan_permit);
        let Some(completed_job) = self.database.find_scan_job(job_id).await? else {
            if self.cancellation_requested_in_memory(job_id) {
                Self::stop_local_metadata_worker(&mut local_metadata_worker).await;
                self.clear_cancellation_flag(job_id);
                return Ok(());
            }
            Self::stop_local_metadata_worker(&mut local_metadata_worker).await;
            return Err(ScanJobError::JobNotFound);
        };
        let incremental = completed_job.job_type == "INCREMENTAL_SCAN";
        if !incremental
            && let Err(error) = self
                .prepare_manifest_postprocessing_completion(
                    job_id,
                    defer_local_metadata_worker,
                    uses_local_metadata_outbox,
                    &mut local_metadata_worker,
                )
                .await
        {
            Self::stop_local_metadata_worker(&mut local_metadata_worker).await;
            return Err(error);
        }
        if self
            .finish_cancellation_if_requested(job_id, &mut local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        let options = ScanPostprocessingOptions {
            defer_local_metadata_worker,
            uses_local_metadata_outbox,
            created_items,
            probe,
            metadata,
            thumbnails,
        };
        if incremental {
            return self
                .finish_incremental_scan_postprocessing(
                    &completed_job,
                    options,
                    &mut local_metadata_worker,
                )
                .await;
        }
        self.finish_full_scan_postprocessing(&completed_job, options, &mut local_metadata_worker)
            .await
    }

    async fn run_scan_batches_until_terminal(
        &self,
        job_id: &str,
        batch_size: usize,
        mut scan_permit: OwnedSemaphorePermit,
    ) -> Result<(ScanBatchReport, usize, OwnedSemaphorePermit), ScanJobError> {
        let mut created_items = 0_usize;
        let mut idle_rounds = 0_usize;
        loop {
            let report = self
                .run_batch_with_failure_handling(job_id, batch_size, true)
                .await?;
            if report.processed > 0
                && !report.completed
                && let Some(home) = &self.home
            {
                home.invalidate_scan_batch().await;
            }
            created_items = created_items.saturating_add(report.created_items);
            if report.completed {
                return Ok((report, created_items, scan_permit));
            }
            if self.should_yield_to_realtime(job_id).await? {
                drop(scan_permit);
                scan_permit = self.acquire_scan_lock_for_job(job_id).await?;
            }
            if report.processed == 0 {
                // No progress this round means another worker still has to drain its outbox
                // (or the batch had nothing claimable); an increasing sleep avoids a hot loop on
                // the database without making a busy scan wait longer than 250 ms.
                tokio::time::sleep(scan_idle_batch_backoff(idle_rounds)).await;
                idle_rounds = idle_rounds.saturating_add(1);
            } else {
                idle_rounds = 0;
            }
            tokio::task::yield_now().await;
        }
    }

    async fn prepare_manifest_postprocessing_completion(
        &self,
        job_id: &str,
        defer_local_metadata_worker: bool,
        uses_local_metadata_outbox: bool,
        local_metadata_worker: &mut Option<LocalMetadataWorkerHandle>,
    ) -> Result<(), ScanJobError> {
        if !defer_local_metadata_worker {
            return Ok(());
        }
        self.materialize_manifest_postprocessing_targets_unlocked(job_id)
            .await?;
        self.verify_manifest_postprocessing_target_roots(job_id)
            .await?;
        if !uses_local_metadata_outbox {
            *local_metadata_worker = Some(self.start_local_metadata_worker(job_id));
        }
        Ok(())
    }

    async fn finish_incremental_scan_postprocessing(
        &self,
        completed_job: &StoredScanJob,
        options: ScanPostprocessingOptions,
        local_metadata_worker: &mut Option<LocalMetadataWorkerHandle>,
    ) -> Result<(), ScanJobError> {
        let ScanPostprocessingOptions {
            uses_local_metadata_outbox,
            created_items,
            probe,
            metadata,
            thumbnails,
            ..
        } = options;
        let job_id = &completed_job.id;
        if let Err(error) = self.wait_for_local_metadata(job_id).await {
            Self::stop_local_metadata_worker(local_metadata_worker).await;
            return Err(error);
        }
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        Self::stop_local_metadata_worker(local_metadata_worker).await;
        self.run_probe_after_scan(job_id, probe).await?;
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        self.run_thumbnails_after_incremental_scan(job_id, thumbnails)
            .await?;
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        for target_type in ["SOURCE", "ITEM"] {
            self.database
                .skip_pending_scan_job_target_stage(job_id, target_type, "THUMBNAIL")
                .await?;
        }
        self.database
            .clear_completed_scan_job_targets(job_id)
            .await?;
        let strm_probe_scheduled = self
            .schedule_incremental_completion_followups(
                completed_job,
                uses_local_metadata_outbox,
                metadata,
            )
            .await;
        self.run_auto_library_cover_after_scan(job_id).await?;
        self.flush_home_after_scan_terminal().await;
        self.publish_media_added_event(completed_job, created_items)
            .await;
        if !strm_probe_scheduled {
            self.database.clear_scan_job_paths(job_id).await?;
        }
        if created_items >= INCREMENTAL_STATISTICS_REFRESH_MIN_CREATED_ITEMS {
            self.database.spawn_bulk_change_statistics_refresh();
        }
        Ok(())
    }

    async fn schedule_incremental_completion_followups(
        &self,
        completed_job: &StoredScanJob,
        uses_local_metadata_outbox: bool,
        metadata: Option<MetadataReidentifyService>,
    ) -> bool {
        if !completed_job.auto_metadata_match {
            return false;
        }
        if !uses_local_metadata_outbox
            && self.metadata_selection.is_none()
            && let Some(metadata) = metadata
        {
            self.schedule_online_metadata_after_incremental_scan(&completed_job.id, metadata)
                .await;
        }
        if let Some(strm_probe) = self.strm_probe.clone() {
            self.schedule_strm_probe_after_incremental_scan(
                &completed_job.id,
                &completed_job.library_id,
                strm_probe,
            )
            .await
        } else {
            false
        }
    }

    async fn finish_full_scan_postprocessing(
        &self,
        completed_job: &StoredScanJob,
        options: ScanPostprocessingOptions,
        local_metadata_worker: &mut Option<LocalMetadataWorkerHandle>,
    ) -> Result<(), ScanJobError> {
        let ScanPostprocessingOptions {
            defer_local_metadata_worker,
            uses_local_metadata_outbox,
            created_items,
            probe,
            metadata,
            thumbnails,
        } = options;
        let job_id = &completed_job.id;
        if let Err(error) = self.database.retry_failed_scan_job_targets(job_id).await {
            Self::stop_local_metadata_worker(local_metadata_worker).await;
            return Err(error.into());
        }
        if uses_local_metadata_outbox {
            self.skip_full_scan_metadata_targets(job_id).await?;
        }
        if let Err(error) = self.wait_for_local_metadata(job_id).await {
            Self::stop_local_metadata_worker(local_metadata_worker).await;
            return Err(error);
        }
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        Self::stop_local_metadata_worker(local_metadata_worker).await;
        if Box::pin(self.run_full_scan_probe_and_metadata_stages(
            job_id,
            defer_local_metadata_worker,
            probe,
            local_metadata_worker,
        ))
        .await?
        {
            return Ok(());
        }
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        self.update_activity(job_id, Some("视频缩略图"), "POSTPROCESSING")
            .await?;
        if defer_local_metadata_worker {
            self.verify_manifest_postprocessing_target_roots(job_id)
                .await?;
        }
        if uses_local_metadata_outbox && thumbnails.is_some() {
            self.wait_for_local_metadata_images(job_id).await?;
            if self
                .finish_cancellation_if_requested(job_id, local_metadata_worker)
                .await?
            {
                return Ok(());
            }
        }
        self.run_thumbnails_after_scan(job_id, thumbnails).await?;
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(());
        }
        self.complete_full_scan_postprocessing(
            completed_job,
            uses_local_metadata_outbox,
            created_items,
            metadata,
            local_metadata_worker,
        )
        .await
    }

    async fn set_file_change_state(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        revision: i64,
        state: &str,
        error: Option<&str>,
    ) -> Result<bool, ScanJobError> {
        Ok(self
            .database
            .set_scan_job_file_change_state(
                job_id,
                &change.library_root_id,
                &change.relative_path,
                revision,
                state,
                error,
            )
            .await?)
    }

    async fn revert_file_change_to_pending(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        revision: i64,
    ) -> Result<(), ScanJobError> {
        self.set_file_change_state(job_id, change, revision, "PENDING", None)
            .await?;
        Ok(())
    }

    async fn claim_queued_file_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        cancellation: &AtomicBool,
    ) -> Result<Option<(i64, bool)>, ScanJobError> {
        if cancellation.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(revision) = change.file_change_revision else {
            return Err(StorageError::Conflict(
                "scan file change is missing its revision".to_owned(),
            )
            .into());
        };
        if !self
            .set_file_change_state(job_id, change, revision, "RUNNING", None)
            .await?
        {
            return Ok(Some((revision, false)));
        }
        if cancellation.load(Ordering::Acquire) {
            self.revert_file_change_to_pending(job_id, change, revision)
                .await?;
            return Ok(None);
        }
        Ok(Some((revision, true)))
    }

    async fn list_directory_media_sources_cached(
        &self,
        cache: &mut HashMap<(String, String), Arc<IndexedDirectoryMediaSources>>,
        library_root_id: &str,
        relative_directory: &str,
    ) -> Result<Arc<IndexedDirectoryMediaSources>, ScanJobError> {
        let key = (library_root_id.to_owned(), relative_directory.to_owned());
        if let Some(cached) = cache.get(&key) {
            return Ok(Arc::clone(cached));
        }
        if cache.len() >= MAX_CACHED_FILE_CHANGE_DIRECTORIES {
            cache.clear();
        }
        let sources = self
            .database
            .list_media_sources_for_external_subtitle(library_root_id, relative_directory)
            .await?;
        let indexed = Arc::new(IndexedDirectoryMediaSources::from_sources(sources));
        cache.insert(key, Arc::clone(&indexed));
        Ok(indexed)
    }

    pub(super) async fn process_queued_external_subtitle_changes(
        &self,
        job_id: &str,
        batch_size: usize,
        cancellation: &AtomicBool,
    ) -> Result<(), ScanJobError> {
        self.database
            .requeue_running_scan_job_file_changes(job_id)
            .await?;
        let limit = i64::try_from(batch_size.max(1)).unwrap_or(i64::MAX);
        let mut after = None;
        let mut sources_cache = HashMap::new();
        loop {
            let changes = self
                .database
                .list_pending_scan_job_file_changes(job_id, after.as_ref(), limit)
                .await?;
            if changes.is_empty() {
                return Ok(());
            }
            let mut restart_from_beginning = false;
            for change in &changes {
                if !matches!(
                    classify_queued_file_change_kind(Path::new(&change.relative_path)),
                    Some(QueuedFileChangeKind::ExternalSubtitle)
                ) {
                    continue;
                }
                let Some((revision, claimed)) = self
                    .claim_queued_file_change(job_id, change, cancellation)
                    .await?
                else {
                    return Ok(());
                };
                if !claimed {
                    restart_from_beginning = true;
                    continue;
                }
                match self
                    .apply_queued_external_subtitle_change(
                        job_id,
                        change,
                        revision,
                        cancellation,
                        &mut sources_cache,
                    )
                    .await?
                {
                    QueuedFileChangeStep::Cancelled => return Ok(()),
                    QueuedFileChangeStep::Applied(applied) => restart_from_beginning |= !applied,
                }
            }
            after = if restart_from_beginning {
                None
            } else {
                changes.into_iter().last()
            };
        }
    }

    pub(super) async fn process_queued_media_info_changes(
        &self,
        job_id: &str,
        batch_size: usize,
        cancellation: &AtomicBool,
    ) -> Result<(), ScanJobError> {
        let _ = Box::pin(self.process_queued_media_info_changes_inner(
            job_id,
            batch_size,
            cancellation,
        ))
        .await?;
        Ok(())
    }

    /// Processes all non-subtitle queued file changes (`MediaInfo`, `Danmaku`, and
    /// `MetadataSidecar`) in a single paginated scan of `scan_job_file_changes`.
    ///
    /// Returns `Ok(Some(saw_external_subtitle))` when the sweep completed without cancellation, or
    /// `Ok(None)` when cancelled early.
    async fn process_queued_media_info_changes_inner(
        &self,
        job_id: &str,
        batch_size: usize,
        cancellation: &AtomicBool,
    ) -> Result<Option<bool>, ScanJobError> {
        self.database
            .requeue_running_scan_job_file_changes(job_id)
            .await?;
        let limit = i64::try_from(batch_size.max(1)).unwrap_or(i64::MAX);
        let enricher = build_local_metadata_enricher(
            &self.database,
            self.people.as_ref(),
            self.local_nfo.as_ref(),
            self.metadata_dir.as_deref(),
            &self.resources,
        );
        let mut canonical_cache = SidecarCanonicalPathCache::default();
        let mut dir_sources_cache = HashMap::new();
        let mut saw_external_subtitle = false;
        let mut after = None;
        loop {
            let changes = self
                .database
                .list_pending_scan_job_file_changes(job_id, after.as_ref(), limit)
                .await?;
            if changes.is_empty() {
                return Ok(Some(saw_external_subtitle));
            }

            let mut media_info_changes = Vec::new();
            let mut danmaku_changes = Vec::new();
            let mut metadata_sidecar_changes = Vec::new();
            for change in &changes {
                match classify_queued_file_change_kind(Path::new(&change.relative_path)) {
                    Some(QueuedFileChangeKind::ExternalSubtitle) => {
                        saw_external_subtitle = true;
                    }
                    Some(QueuedFileChangeKind::MediaInfo) => media_info_changes.push(change),
                    Some(QueuedFileChangeKind::Danmaku) => danmaku_changes.push(change),
                    Some(QueuedFileChangeKind::MetadataSidecar) => {
                        metadata_sidecar_changes.push(change);
                    }
                    None => {}
                }
            }

            let mut restart_from_beginning = false;
            for change in media_info_changes {
                let Some((revision, claimed)) = self
                    .claim_queued_file_change(job_id, change, cancellation)
                    .await?
                else {
                    return Ok(None);
                };
                if !claimed {
                    restart_from_beginning = true;
                    continue;
                }
                match self
                    .apply_queued_media_info_change(
                        job_id,
                        change,
                        revision,
                        cancellation,
                        &mut dir_sources_cache,
                    )
                    .await?
                {
                    QueuedFileChangeStep::Cancelled => return Ok(None),
                    QueuedFileChangeStep::Applied(applied) => restart_from_beginning |= !applied,
                }
            }

            for change in danmaku_changes {
                let Some((revision, claimed)) = self
                    .claim_queued_file_change(job_id, change, cancellation)
                    .await?
                else {
                    return Ok(None);
                };
                if !claimed {
                    restart_from_beginning = true;
                    continue;
                }
                match self
                    .apply_queued_danmaku_change(
                        job_id,
                        change,
                        revision,
                        cancellation,
                        &mut dir_sources_cache,
                    )
                    .await?
                {
                    QueuedFileChangeStep::Cancelled => return Ok(None),
                    QueuedFileChangeStep::Applied(applied) => restart_from_beginning |= !applied,
                }
            }

            if !metadata_sidecar_changes.is_empty() {
                match Box::pin(self.process_metadata_sidecar_change_page(
                    job_id,
                    &metadata_sidecar_changes,
                    cancellation,
                    &enricher,
                    &mut canonical_cache,
                ))
                .await?
                {
                    QueuedFileChangeStep::Cancelled => return Ok(None),
                    QueuedFileChangeStep::Applied(applied) => restart_from_beginning |= !applied,
                }
            }

            drop(metadata_sidecar_changes);
            after = if restart_from_beginning {
                None
            } else {
                changes.into_iter().last()
            };
        }
    }

    async fn apply_queued_external_subtitle_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        revision: i64,
        cancellation: &AtomicBool,
        sources_cache: &mut HashMap<(String, String), Arc<IndexedDirectoryMediaSources>>,
    ) -> Result<QueuedFileChangeStep, ScanJobError> {
        let sidecar_relative_path = Path::new(&change.relative_path);
        let relative_directory = sidecar_relative_path
            .parent()
            .map(|directory| directory.to_string_lossy().into_owned())
            .unwrap_or_default();
        let indexed_sources = self
            .list_directory_media_sources_cached(
                sources_cache,
                &change.library_root_id,
                &relative_directory,
            )
            .await?;
        let candidate_sources = sidecar_relative_path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(|stem| indexed_sources.sources_for_subtitle_stem(stem))
            .unwrap_or_default();
        let mut tracks = Vec::new();
        for source in candidate_sources {
            let media_path = Path::new(&source.root_path).join(&source.relative_path);
            let sidecar_path = Path::new(&source.root_path).join(&change.relative_path);
            if media_path.parent() != sidecar_path.parent() {
                continue;
            }
            let Some(subtitle) = crate::application::probe::external_subtitle_for_media(
                &media_path,
                &sidecar_path,
                &source.root_path,
            ) else {
                continue;
            };
            let source_kind = if is_strm_file(Path::new(&source.relative_path)) {
                "STRM_URL"
            } else {
                "LOCAL_FILE"
            };
            tracks.push(crate::storage::StoredSubtitleStream {
                media_source_id: source.source_id.clone(),
                item_id: source.item_id.clone(),
                source_kind: source_kind.to_owned(),
                probe_status: source.probe_status.clone(),
                root_path: source.root_path.clone(),
                relative_path: source.relative_path.clone(),
                stream_index: -1,
                stream_type: "SUBTITLE".to_owned(),
                codec: subtitle.codec,
                language: subtitle.language,
                title: subtitle.title,
                details_json: None,
                external_path: Some(subtitle.relative_path),
                is_external: true,
                is_default: subtitle.is_default,
                is_forced: subtitle.is_forced,
            });
        }
        if cancellation.load(Ordering::Acquire) {
            self.revert_file_change_to_pending(job_id, change, revision)
                .await?;
            return Ok(QueuedFileChangeStep::Cancelled);
        }
        let applied = self
            .database
            .apply_scan_external_subtitle_file_change(job_id, change, &tracks)
            .await?;
        Ok(QueuedFileChangeStep::Applied(applied))
    }

    async fn apply_queued_media_info_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        revision: i64,
        cancellation: &AtomicBool,
        sources_cache: &mut HashMap<(String, String), Arc<IndexedDirectoryMediaSources>>,
    ) -> Result<QueuedFileChangeStep, ScanJobError> {
        let sidecar_relative_path = Path::new(&change.relative_path);
        let Some(sidecar_source_stem) = media_info_sidecar_source_stem(sidecar_relative_path)
        else {
            return Ok(QueuedFileChangeStep::Applied(true));
        };
        let relative_directory = sidecar_relative_path
            .parent()
            .map(|directory| directory.to_string_lossy().into_owned())
            .unwrap_or_default();
        let indexed_sources = self
            .list_directory_media_sources_cached(
                sources_cache,
                &change.library_root_id,
                &relative_directory,
            )
            .await?;
        let strm_sources = indexed_sources
            .sources_for_exact_stem(sidecar_source_stem)
            .into_iter()
            .filter(|source| {
                let media_relative_path = Path::new(&source.relative_path);
                let media_path = Path::new(&source.root_path).join(media_relative_path);
                let sidecar_path = Path::new(&source.root_path).join(sidecar_relative_path);
                media_path.parent() == sidecar_path.parent() && is_strm_file(media_relative_path)
            })
            .collect::<Vec<_>>();

        if cancellation.load(Ordering::Acquire) {
            self.revert_file_change_to_pending(job_id, change, revision)
                .await?;
            return Ok(QueuedFileChangeStep::Cancelled);
        }
        let applied = if change.change_kind == "REMOVE" {
            let clear_source_ids = strm_sources
                .iter()
                .map(|source| source.source_id.clone())
                .collect::<Vec<_>>();
            self.database
                .save_media_probe_for_scan_file_change(job_id, change, &[], &clear_source_ids)
                .await?
        } else if strm_sources.is_empty() {
            self.database
                .save_media_probe_for_scan_file_change(job_id, change, &[], &[])
                .await?
        } else {
            let root_path = &strm_sources[0].root_path;
            let result = match crate::application::probe::read_media_info_sidecar_from_root(
                root_path,
                &change.relative_path,
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    let marked = self
                        .set_file_change_state(
                            job_id,
                            change,
                            revision,
                            "FAILED",
                            Some("INVALID_MEDIA_INFO"),
                        )
                        .await?;
                    return Ok(QueuedFileChangeStep::Applied(marked));
                }
            };
            let detail_json = result
                .streams
                .iter()
                .map(|stream| {
                    if stream.details.is_empty() {
                        None
                    } else {
                        serde_json::to_string(&stream.details).ok()
                    }
                })
                .collect::<Vec<_>>();
            let streams = result
                .streams
                .iter()
                .zip(detail_json.iter())
                .map(|(stream, details)| crate::storage::MediaStreamUpdate {
                    stream_index: stream.stream_index,
                    stream_type: stream.stream_type.as_str(),
                    codec: stream.codec.as_deref(),
                    language: stream.language.as_deref(),
                    title: stream.title.as_deref(),
                    details_json: details.as_deref(),
                    external_path: None,
                    is_external: false,
                    is_default: stream.is_default,
                    is_forced: stream.is_forced,
                })
                .collect::<Vec<_>>();
            let chapters = Vec::new();
            let updates = strm_sources
                .iter()
                .map(|source| crate::storage::MediaProbeUpdate {
                    source_id: &source.source_id,
                    container: result.container.as_deref(),
                    source_size: result.source_size,
                    duration_ticks: result.duration_ticks,
                    bitrate: result.bitrate,
                    streams: &streams,
                    chapters: &chapters,
                    preserve_external_streams: true,
                })
                .collect::<Vec<_>>();
            if cancellation.load(Ordering::Acquire) {
                self.revert_file_change_to_pending(job_id, change, revision)
                    .await?;
                return Ok(QueuedFileChangeStep::Cancelled);
            }
            self.database
                .save_media_probe_for_scan_file_change(job_id, change, &updates, &[])
                .await?
        };
        Ok(QueuedFileChangeStep::Applied(applied))
    }

    async fn apply_queued_danmaku_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        revision: i64,
        cancellation: &AtomicBool,
        sources_cache: &mut HashMap<(String, String), Arc<IndexedDirectoryMediaSources>>,
    ) -> Result<QueuedFileChangeStep, ScanJobError> {
        let sidecar_relative_path = Path::new(&change.relative_path);
        let relative_directory = sidecar_relative_path
            .parent()
            .map(|directory| directory.to_string_lossy().into_owned())
            .unwrap_or_default();
        let indexed_sources = self
            .list_directory_media_sources_cached(
                sources_cache,
                &change.library_root_id,
                &relative_directory,
            )
            .await?;
        let matching_sources = indexed_sources.sources_for_danmaku_path(sidecar_relative_path);

        let applied = if change.change_kind == "REMOVE" {
            let missing_source_ids = matching_sources
                .iter()
                .map(|source| source.source_id.clone())
                .collect::<Vec<_>>();
            self.database
                .apply_scan_danmaku_file_change(job_id, change, &[], &missing_source_ids)
                .await?
        } else if matching_sources.is_empty() {
            self.database
                .apply_scan_danmaku_file_change(job_id, change, &[], &[])
                .await?
        } else {
            let root_path = Path::new(&matching_sources[0].root_path);
            let bytes = match crate::application::danmaku::read_danmaku_sidecar_from_root(
                root_path,
                sidecar_relative_path,
            )
            .await
            {
                Ok(bytes) if crate::application::danmaku::validate_danmaku_xml(&bytes).is_ok() => {
                    bytes
                }
                _ => {
                    let marked = self
                        .set_file_change_state(
                            job_id,
                            change,
                            revision,
                            "FAILED",
                            Some("INVALID_DANMAKU_XML"),
                        )
                        .await?;
                    return Ok(QueuedFileChangeStep::Applied(marked));
                }
            };
            if cancellation.load(Ordering::Acquire) {
                self.revert_file_change_to_pending(job_id, change, revision)
                    .await?;
                return Ok(QueuedFileChangeStep::Cancelled);
            }
            let fingerprint = crate::application::danmaku::fingerprint(&bytes);
            let ids = matching_sources
                .iter()
                .map(|_| uuid::Uuid::now_v7().to_string())
                .collect::<Vec<_>>();
            let tracks = matching_sources
                .iter()
                .zip(&ids)
                .map(|(source, id)| crate::storage::NewDanmakuTrack {
                    id,
                    media_source_id: &source.source_id,
                    relative_path: &change.relative_path,
                    provider: None,
                    provider_anime_id: None,
                    provider_episode_id: None,
                    fingerprint: Some(&fingerprint),
                    status: "READY",
                    error_code: None,
                })
                .collect::<Vec<_>>();
            self.database
                .apply_scan_danmaku_file_change(job_id, change, &tracks, &[])
                .await?
        };
        Ok(QueuedFileChangeStep::Applied(applied))
    }

    async fn process_metadata_sidecar_change_page(
        &self,
        job_id: &str,
        changes: &[&StoredScanJobPath],
        cancellation: &AtomicBool,
        enricher: &MetadataEnricher,
        canonical_cache: &mut SidecarCanonicalPathCache,
    ) -> Result<QueuedFileChangeStep, ScanJobError> {
        // Batch-load filesystem entries per root and group NFO/image sidecars by parent directory
        // so multiple sidecars in the same folder share one media-source lookup and cached canonical
        // parent resolution.
        let mut paths_by_root = BTreeMap::<&str, Vec<String>>::new();
        let mut edl_changes = Vec::new();
        let mut grouped = BTreeMap::<(String, String, bool), Vec<&StoredScanJobPath>>::new();
        for change in changes {
            let relative_path = Path::new(&change.relative_path);
            let is_unconsumed_edl = relative_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("edl"));
            if is_unconsumed_edl {
                edl_changes.push(*change);
                continue;
            }
            paths_by_root
                .entry(change.library_root_id.as_str())
                .or_default()
                .push(change.relative_path.clone());
            let parent_dir = relative_path
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            let is_extrafanart = is_extrafanart_image_relative_path(relative_path);
            grouped
                .entry((change.library_root_id.clone(), parent_dir, is_extrafanart))
                .or_default()
                .push(*change);
        }

        let mut all_applied = true;
        for change in edl_changes {
            let Some((revision, claimed)) = self
                .claim_queued_file_change(job_id, change, cancellation)
                .await?
            else {
                return Ok(QueuedFileChangeStep::Cancelled);
            };
            if !claimed {
                all_applied = false;
                continue;
            }
            let completed = self
                .set_file_change_state(job_id, change, revision, "DONE", None)
                .await?;
            all_applied &= completed;
        }

        let mut entries_by_root =
            HashMap::<String, HashMap<String, crate::storage::StoredFilesystemEntry>>::new();
        for (root_id, mut paths) in paths_by_root {
            paths.sort_unstable();
            paths.dedup();
            let entries = self
                .database
                .list_filesystem_entries_for_paths(root_id, &paths)
                .await?;
            entries_by_root.insert(root_id.to_owned(), entries);
        }

        let mut any_home_changed = false;
        for ((root_id, _, _), group_changes) in grouped {
            let root_entries = entries_by_root.get(&root_id);
            let mut group_sources: Option<GroupLocalMetadataSources> = None;
            for change in group_changes {
                let Some((revision, claimed)) = self
                    .claim_queued_file_change(job_id, change, cancellation)
                    .await?
                else {
                    if any_home_changed {
                        if let Some(home) = &self.home {
                            home.invalidate_directory();
                        }
                        self.user_events.publish_home_coalesced().await;
                    }
                    return Ok(QueuedFileChangeStep::Cancelled);
                };
                if !claimed {
                    all_applied = false;
                    continue;
                }
                let Some(entry) =
                    root_entries.and_then(|entries| entries.get(&change.relative_path))
                else {
                    let completed = self
                        .set_file_change_state(job_id, change, revision, "DONE", None)
                        .await?;
                    all_applied &= completed;
                    continue;
                };
                if group_sources.is_none() {
                    let loaded = self
                        .database
                        .list_scan_local_metadata_sources_for_file_change(std::slice::from_ref(
                            &entry.id,
                        ))
                        .await?;
                    group_sources = Some(GroupLocalMetadataSources::from_sources(loaded));
                }
                let Some(indexed_group) = group_sources.as_ref() else {
                    continue;
                };
                let sources = indexed_group.sources.as_slice();
                if sources.is_empty() {
                    let completed = self
                        .set_file_change_state(job_id, change, revision, "DONE", None)
                        .await?;
                    all_applied &= completed;
                    continue;
                }

                let relative_path = Path::new(&change.relative_path);
                let is_nfo = relative_path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("nfo"));
                let root_path = Path::new(&sources[0].root_path);
                let sidecar_path = if change.change_kind == "REMOVE" {
                    root_path.join(relative_path)
                } else {
                    let max_bytes = if is_nfo {
                        1_048_576
                    } else {
                        MAX_CHANGED_LOCAL_IMAGE_BYTES
                    };
                    let Some(path) = canonical_cache
                        .safe_changed_sidecar_path(root_path, relative_path, max_bytes)
                        .await
                    else {
                        let error = if is_nfo {
                            "INVALID_NFO"
                        } else {
                            "INVALID_IMAGE"
                        };
                        let marked = self
                            .set_file_change_state(job_id, change, revision, "FAILED", Some(error))
                            .await?;
                        all_applied &= marked;
                        continue;
                    };
                    path
                };
                if cancellation.load(Ordering::Acquire) {
                    self.revert_file_change_to_pending(job_id, change, revision)
                        .await?;
                    if any_home_changed {
                        if let Some(home) = &self.home {
                            home.invalidate_directory();
                        }
                        self.user_events.publish_home_coalesced().await;
                    }
                    return Ok(QueuedFileChangeStep::Cancelled);
                }

                let (state, error, changed_result) = if is_nfo {
                    match enricher
                        .enrich_scan_local_metadata_file_change_nfo(
                            indexed_group.clone_sources_for_nfo(&sidecar_path),
                            &sidecar_path,
                        )
                        .await
                    {
                        Ok(result) if result.report.nfo_failed > 0 => {
                            ("FAILED", Some("NFO_ENRICHMENT_FAILED"), false)
                        }
                        Ok(result) => ("DONE", None, result.report.nfo_loaded > 0),
                        Err(_) => ("FAILED", Some("NFO_PROCESSING_FAILED"), false),
                    }
                } else {
                    match enricher
                        .index_scan_local_metadata_file_change_image(
                            sources,
                            &sidecar_path,
                            change.change_kind == "REMOVE",
                        )
                        .await
                    {
                        Ok(changed_count) => ("DONE", None, changed_count > 0),
                        Err(_) => ("FAILED", Some("IMAGE_PROCESSING_FAILED"), false),
                    }
                };
                let marked = self
                    .set_file_change_state(job_id, change, revision, state, error)
                    .await?;
                all_applied &= marked;
                any_home_changed |= marked && changed_result;
            }
        }
        if any_home_changed {
            if let Some(home) = &self.home {
                home.invalidate_directory();
            }
            self.user_events.publish_home_coalesced().await;
        }
        Ok(QueuedFileChangeStep::Applied(all_applied))
    }

    async fn skip_full_scan_metadata_targets(&self, job_id: &str) -> Result<(), ScanJobError> {
        for target_type in ["SOURCE", "ITEM"] {
            self.database
                .skip_pending_scan_job_target_stage(job_id, target_type, "METADATA")
                .await?;
        }
        Ok(())
    }

    async fn run_full_scan_probe_and_metadata_stages(
        &self,
        job_id: &str,
        defer_local_metadata_worker: bool,
        probe: Option<MediaProbeService>,
        local_metadata_worker: &mut Option<LocalMetadataWorkerHandle>,
    ) -> Result<bool, ScanJobError> {
        self.update_activity(job_id, Some("媒体探测"), "POSTPROCESSING")
            .await?;
        if defer_local_metadata_worker {
            self.verify_manifest_postprocessing_target_roots(job_id)
                .await?;
        }
        let cancellation = self.cancellation_flag(job_id);
        let saw_external_subtitle = Box::pin(self.process_queued_media_info_changes_inner(
            job_id,
            BACKGROUND_SCAN_BATCH_SIZE,
            &cancellation,
        ))
        .await?
        .unwrap_or(false);
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(true);
        }
        self.run_probe_after_scan(job_id, probe).await?;
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(true);
        }
        if saw_external_subtitle {
            self.process_queued_external_subtitle_changes(
                job_id,
                BACKGROUND_SCAN_BATCH_SIZE,
                &cancellation,
            )
            .await?;
        }
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(true);
        }
        self.update_activity(job_id, Some("本地元数据"), "POSTPROCESSING")
            .await?;
        if defer_local_metadata_worker {
            self.verify_manifest_postprocessing_target_roots(job_id)
                .await?;
        }
        self.run_metadata_after_scan(job_id).await?;
        if self
            .finish_cancellation_if_requested(job_id, local_metadata_worker)
            .await?
        {
            return Ok(true);
        }
        self.update_activity(job_id, Some("媒体库封面"), "POSTPROCESSING")
            .await?;
        self.run_auto_library_cover_after_scan(job_id).await?;
        Ok(false)
    }

    async fn complete_full_scan_postprocessing(
        &self,
        completed_job: &StoredScanJob,
        uses_local_metadata_outbox: bool,
        created_items: usize,
        metadata: Option<MetadataReidentifyService>,
        local_metadata_worker: &mut Option<LocalMetadataWorkerHandle>,
    ) -> Result<(), ScanJobError> {
        let job_id = &completed_job.id;
        self.database
            .clear_completed_scan_job_targets(job_id)
            .await?;
        let completed = self
            .database
            .complete_scan_job_postprocessing(job_id)
            .await?;
        if !completed {
            if self.database.fail_scan_job_postprocessing(job_id).await? {
                self.record_event(
                    job_id,
                    "ERROR",
                    "POSTPROCESSING_FAILED",
                    "扫描后处理失败，可重试未完成目标",
                    "{}",
                )
                .await;
            }
            Self::stop_local_metadata_worker(local_metadata_worker).await;
            self.flush_home_after_scan_terminal().await;
            return Ok(());
        }
        if let Err(error) = self
            .database
            .cleanup_completed_scan_manifest_payloads()
            .await
        {
            tracing::warn!(job_id, %error, "completed scan manifest payload cleanup failed");
        }
        self.database.spawn_bulk_change_statistics_refresh();
        self.database.spawn_removed_media_item_purge();
        if completed_job.auto_metadata_match
            && !uses_local_metadata_outbox
            && let Some(metadata) = metadata
        {
            self.schedule_online_metadata_after_scan(job_id, metadata)
                .await;
        }
        self.flush_home_after_scan_terminal().await;
        self.publish_media_added_event(completed_job, created_items)
            .await;
        Ok(())
    }

    async fn run_auto_library_cover_after_scan(&self, job_id: &str) -> Result<(), ScanJobError> {
        let Some(covers) = self.library_covers.as_ref() else {
            return Ok(());
        };
        let Some(job) = self.database.find_scan_job(job_id).await? else {
            return Ok(());
        };
        let Ok(library_id) = job.library_id.parse::<LibraryId>() else {
            tracing::warn!(
                job_id,
                library_id = %job.library_id,
                "automatic library cover generation skipped for invalid library ID"
            );
            return Ok(());
        };
        match covers.generate_if_eligible(library_id).await {
            Ok(AutoLibraryCoverResult::Generated) => {
                self.record_event(
                    job_id,
                    "INFO",
                    "LIBRARY_COVER_GENERATED",
                    "已自动生成媒体库封面",
                    "{}",
                )
                .await;
            }
            Ok(
                AutoLibraryCoverResult::BelowThreshold
                | AutoLibraryCoverResult::ExistingCover
                | AutoLibraryCoverResult::TaskNotRegistered
                | AutoLibraryCoverResult::AlreadyHandled,
            ) => {}
            Err(error) => {
                tracing::warn!(job_id, %error, "automatic library cover generation failed");
                self.record_event(
                    job_id,
                    "ERROR",
                    "LIBRARY_COVER_FAILED",
                    "自动媒体库封面生成失败",
                    "{}",
                )
                .await;
            }
        }
        Ok(())
    }

    async fn acquire_scan_lock(&self) -> Result<OwnedSemaphorePermit, ScanJobError> {
        Arc::clone(&self.scan_lock)
            .acquire_owned()
            .await
            .map_err(|_| ScanJobError::ScanLockClosed)
    }

    async fn has_blocking_incremental_scan(
        &self,
        is_postprocessing_target_materializer: bool,
    ) -> Result<bool, ScanJobError> {
        if is_postprocessing_target_materializer {
            Ok(self
                .database
                .has_running_scan_job_type("INCREMENTAL_SCAN")
                .await?)
        } else {
            Ok(self
                .database
                .has_active_scan_job_type("INCREMENTAL_SCAN")
                .await?)
        }
    }

    pub(in crate::application::scanner) async fn acquire_scan_lock_for_job(
        &self,
        job_id: &str,
    ) -> Result<OwnedSemaphorePermit, ScanJobError> {
        let mut database_wait_retry = 0_usize;
        loop {
            let job = self.database.find_scan_job(job_id).await?;
            let Some(job) = job else {
                return self.acquire_scan_lock().await;
            };
            if job.job_type == "INCREMENTAL_SCAN"
                && self
                    .database
                    .has_unready_manifest_target_materialization_for_library(&job.library_id)
                    .await?
            {
                tokio::time::sleep(scan_lock_database_wait_backoff(database_wait_retry)).await;
                database_wait_retry = database_wait_retry.saturating_add(1);
                continue;
            }
            let is_postprocessing_target_materializer = job.job_type == "RECONCILE_LIBRARY"
                && job.status == "COMPLETED"
                && job.scan_phase == "POSTPROCESSING"
                && self
                    .database
                    .has_unready_manifest_target_materialization_for_library(&job.library_id)
                    .await?;
            let is_full_scan = (job.job_type != "INCREMENTAL_SCAN"
                && matches!(job.status.as_str(), "PENDING" | "RUNNING")
                && job.scan_phase != "POSTPROCESSING"
                && !job.cancel_requested)
                || is_postprocessing_target_materializer;
            if is_full_scan
                && self
                    .has_blocking_incremental_scan(is_postprocessing_target_materializer)
                    .await?
            {
                tokio::time::sleep(scan_lock_database_wait_backoff(database_wait_retry)).await;
                database_wait_retry = database_wait_retry.saturating_add(1);
                continue;
            }

            let permit = self.acquire_scan_lock().await?;
            if !is_full_scan
                || !self
                    .has_blocking_incremental_scan(is_postprocessing_target_materializer)
                    .await?
            {
                return Ok(permit);
            }
            drop(permit);
            tokio::time::sleep(scan_lock_database_wait_backoff(database_wait_retry)).await;
            database_wait_retry = database_wait_retry.saturating_add(1);
        }
    }

    async fn should_yield_to_realtime(&self, job_id: &str) -> Result<bool, ScanJobError> {
        let Some(job) = self.database.find_scan_job(job_id).await? else {
            return Ok(false);
        };
        if job.job_type == "INCREMENTAL_SCAN"
            || !matches!(job.status.as_str(), "PENDING" | "RUNNING")
            || job.scan_phase == "POSTPROCESSING"
            || job.cancel_requested
        {
            return Ok(false);
        }
        self.database
            .has_active_scan_job_type("INCREMENTAL_SCAN")
            .await
            .map_err(ScanJobError::from)
    }

    pub(in crate::application::scanner) async fn effective_scan_concurrency(
        &self,
        configured: i64,
    ) -> usize {
        self.resources
            .background_concurrency(usize::try_from(configured).unwrap_or(1))
            .await
    }

    async fn run_thumbnails_after_scan(
        &self,
        job_id: &str,
        thumbnails: Option<ThumbnailService>,
    ) -> Result<(), ScanJobError> {
        if self.database.find_scan_job(job_id).await?.is_none() {
            return Ok(());
        }
        let Some(thumbnails) = thumbnails else {
            self.database
                .skip_pending_scan_job_target_stage(job_id, "ITEM", "THUMBNAIL")
                .await?;
            return Ok(());
        };
        self.database
            .ensure_scan_job_thumbnail_targets(job_id)
            .await?;
        let started = Instant::now();
        match thumbnails.generate_scan_job(job_id).await {
            Ok(report) => {
                let items = report
                    .considered
                    .saturating_add(report.skipped_strm)
                    .saturating_add(report.skipped_policy);
                let elapsed_ms = started.elapsed().as_millis();
                let details = format!(
                    r#"{{"considered":{},"generated":{},"reused":{},"failed":{},"skippedStrm":{},"skippedPolicy":{},"elapsedMs":{},"itemsPerSecond":{}}}"#,
                    report.considered,
                    report.generated,
                    report.reused,
                    report.failed,
                    report.skipped_strm,
                    report.skipped_policy,
                    elapsed_ms,
                    throughput_per_second(items, elapsed_ms),
                );
                let (level, event_code, message) = if report.failed == 0 {
                    ("INFO", "THUMBNAIL_COMPLETED", "视频缩略图任务完成")
                } else {
                    ("WARN", "THUMBNAIL_FAILED", "部分视频缩略图生成失败")
                };
                self.record_event(job_id, level, event_code, message, &details)
                    .await;
            }
            Err(error) => {
                tracing::warn!(job_id, %error, "scan thumbnail task failed");
                self.record_event(
                    job_id,
                    "ERROR",
                    "THUMBNAIL_FAILED",
                    "视频缩略图任务失败",
                    &format!(
                        r#"{{"elapsedMs":{},"itemsPerSecond":0}}"#,
                        started.elapsed().as_millis()
                    ),
                )
                .await;
            }
        }
        Ok(())
    }

    async fn dispatch_scheduled_online_metadata_job(
        &self,
        scan_job_id: &str,
        metadata: &MetadataReidentifyService,
        job: &crate::application::reidentify::MetadataReidentifyJob,
        context_label: &str,
    ) {
        if let Err(error) = metadata.enqueue_fill_missing_job(job).await {
            tracing::warn!(
                scan_job_id,
                item_count = job.total_count,
                %error,
                "{context_label} completed but automatic metadata matching could not be dispatched"
            );
            self.record_event(
                scan_job_id,
                "ERROR",
                "METADATA_AUTO_MATCH_QUEUE_FAILED",
                "自动元数据匹配任务创建失败",
                "{}",
            )
            .await;
            return;
        }
        let details = format!(
            r#"{{"itemCount":{},"jobId":"{}","mode":"FILL_MISSING"}}"#,
            job.total_count, job.id
        );
        self.record_event(
            scan_job_id,
            "INFO",
            "METADATA_AUTO_MATCH_QUEUED",
            "已提交自动元数据匹配任务",
            &details,
        )
        .await;
    }

    async fn schedule_online_metadata_after_scan(
        &self,
        scan_job_id: &str,
        metadata: MetadataReidentifyService,
    ) {
        let Some(scan_job) = self
            .database
            .find_scan_job(scan_job_id)
            .await
            .ok()
            .flatten()
        else {
            return;
        };
        let Some(library) = self
            .database
            .find_library(&scan_job.library_id)
            .await
            .ok()
            .flatten()
        else {
            return;
        };
        if library.scraper_id.as_deref().is_none() {
            return;
        }
        let Ok(library_id) = scan_job.library_id.parse::<LibraryId>() else {
            tracing::warn!(
                scan_job_id,
                library_id = %scan_job.library_id,
                "automatic metadata matching skipped for invalid library ID"
            );
            return;
        };
        let job = match metadata
            .create_library_refresh_job(&library_id.to_string(), MetadataRefreshMode::FillMissing)
            .await
        {
            Ok(job) => job,
            Err(MetadataReidentifyError::InvalidItemCount) => return,
            Err(_) => {
                tracing::warn!(
                    scan_job_id,
                    "scan completed but automatic metadata matching could not be queued"
                );
                self.record_event(
                    scan_job_id,
                    "ERROR",
                    "METADATA_AUTO_MATCH_QUEUE_FAILED",
                    "自动元数据匹配任务创建失败",
                    "{}",
                )
                .await;
                return;
            }
        };
        self.dispatch_scheduled_online_metadata_job(scan_job_id, &metadata, &job, "scan")
            .await;
    }

    async fn schedule_online_metadata_after_incremental_scan(
        &self,
        scan_job_id: &str,
        metadata: MetadataReidentifyService,
    ) {
        let Some(scan_job) = self
            .database
            .find_scan_job(scan_job_id)
            .await
            .ok()
            .flatten()
        else {
            return;
        };
        let Some(library) = self
            .database
            .find_library(&scan_job.library_id)
            .await
            .ok()
            .flatten()
        else {
            return;
        };
        if library
            .scraper_id
            .as_deref()
            .is_none_or(|scraper_id| scraper_id.trim().is_empty())
        {
            return;
        }
        let Ok(item_ids) = self
            .database
            .list_media_item_ids_for_incremental_scan(scan_job_id)
            .await
        else {
            tracing::warn!(
                scan_job_id,
                "incremental scan completed but affected media items could not be found"
            );
            return;
        };
        for item_ids in item_ids.chunks(100) {
            let job = match metadata.create_fill_missing_job(item_ids.to_vec()).await {
                Ok(job) => job,
                Err(_) => {
                    tracing::warn!(
                        scan_job_id,
                        item_count = item_ids.len(),
                        "incremental scan completed but automatic metadata matching could not be queued"
                    );
                    self.record_event(
                        scan_job_id,
                        "ERROR",
                        "METADATA_AUTO_MATCH_QUEUE_FAILED",
                        "自动元数据匹配任务创建失败",
                        "{}",
                    )
                    .await;
                    continue;
                }
            };
            self.dispatch_scheduled_online_metadata_job(
                scan_job_id,
                &metadata,
                &job,
                "incremental scan",
            )
            .await;
        }
    }

    async fn schedule_strm_probe_after_incremental_scan(
        &self,
        scan_job_id: &str,
        library_id: &str,
        strm_probe: StrmProbeService,
    ) -> bool {
        let Ok(library_id) = library_id.parse::<LibraryId>() else {
            tracing::warn!(
                scan_job_id,
                library_id,
                "incremental scan completed but automatic STRM probe skipped for invalid library ID"
            );
            return false;
        };
        let job = match strm_probe
            .create_configured_incremental_job(scan_job_id, library_id)
            .await
        {
            Ok(Some(job)) => job,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(
                    scan_job_id,
                    %error,
                    "incremental scan completed but automatic STRM probe could not be queued"
                );
                return false;
            }
        };
        let job_id = job.id.clone();
        let worker = strm_probe;
        let database = self.database.clone();
        let scan_job_id_for_cleanup = scan_job_id.to_owned();
        tokio::spawn(async move {
            if let Err(error) = worker.run(&job_id).await {
                tracing::error!(job_id = %job_id, %error, "automatic STRM probe stopped");
            }
            if let Err(error) = database
                .clear_scan_job_paths(&scan_job_id_for_cleanup)
                .await
            {
                tracing::warn!(
                    scan_job_id = %scan_job_id_for_cleanup,
                    %error,
                    "automatic STRM probe finished but scan paths could not be cleared"
                );
            }
        });
        self.record_event(
            scan_job_id,
            "INFO",
            "STRM_MEDIA_INFO_AUTO_QUEUED",
            "已提交新增 STRM 媒体信息识别任务",
            &format!(
                r#"{{"jobId":"{}","itemCount":{}}}"#,
                job.id, job.total_count
            ),
        )
        .await;
        true
    }

    async fn run_metadata_after_scan(&self, job_id: &str) -> Result<(), ScanJobError> {
        if self
            .database
            .get_scan_manifest_by_job(job_id)
            .await?
            .is_some_and(|manifest| manifest.workflow_version == 3)
        {
            return Ok(());
        }
        let Some(job) = self.database.find_scan_job(job_id).await? else {
            return Ok(());
        };
        if self.database.find_library(&job.library_id).await?.is_none() {
            return Ok(());
        }
        let enricher = build_local_metadata_enricher(
            &self.database,
            self.people.as_ref(),
            self.local_nfo.as_ref(),
            self.metadata_dir.as_deref(),
            &self.resources,
        );
        let started = Instant::now();
        let result = enricher.enrich_scan_job(job_id).await;
        match result {
            Ok(report) => {
                let items = report
                    .nfo_loaded
                    .saturating_add(report.nfo_failed)
                    .saturating_add(report.nfo_skipped);
                let elapsed_ms = started.elapsed().as_millis();
                let details = format!(
                    r#"{{"nfoLoaded":{},"nfoFailed":{},"nfoSkipped":{},"imagesFound":{},"elapsedMs":{},"itemsPerSecond":{}}}"#,
                    report.nfo_loaded,
                    report.nfo_failed,
                    report.nfo_skipped,
                    report.images_found,
                    elapsed_ms,
                    throughput_per_second(items, elapsed_ms),
                );
                self.record_event(
                    job_id,
                    "INFO",
                    "METADATA_COMPLETED",
                    "本地元数据处理完成",
                    &details,
                )
                .await;
            }
            Err(_) => {
                tracing::warn!(
                    job_id,
                    "scan completed but local metadata enrichment failed"
                );
                self.record_event(
                    job_id,
                    "ERROR",
                    "METADATA_FAILED",
                    "本地元数据处理失败",
                    &format!(
                        r#"{{"elapsedMs":{},"itemsPerSecond":0}}"#,
                        started.elapsed().as_millis()
                    ),
                )
                .await;
            }
        }
        Ok(())
    }

    async fn run_thumbnails_after_incremental_scan(
        &self,
        job_id: &str,
        thumbnails: Option<ThumbnailService>,
    ) -> Result<(), ScanJobError> {
        if self.database.find_scan_job(job_id).await?.is_none() {
            return Ok(());
        }
        let Some(thumbnails) = thumbnails else {
            return Ok(());
        };
        match thumbnails.generate_incremental_scan(job_id).await {
            Ok(report) => {
                let details = format!(
                    r#"{{"considered":{},"generated":{},"reused":{},"failed":{},"skippedStrm":{},"skippedPolicy":{}}}"#,
                    report.considered,
                    report.generated,
                    report.reused,
                    report.failed,
                    report.skipped_strm,
                    report.skipped_policy,
                );
                let (level, event_code, message) = if report.failed == 0 {
                    ("INFO", "THUMBNAIL_COMPLETED", "局部扫描视频缩略图任务完成")
                } else {
                    ("WARN", "THUMBNAIL_FAILED", "局部扫描视频缩略图任务部分失败")
                };
                self.record_event(job_id, level, event_code, message, &details)
                    .await;
            }
            Err(error) => {
                tracing::warn!(job_id, %error, "incremental scan thumbnail task failed");
                self.record_event(
                    job_id,
                    "WARN",
                    "THUMBNAIL_FAILED",
                    "局部扫描视频缩略图任务失败",
                    "{}",
                )
                .await;
            }
        }
        Ok(())
    }

    async fn run_probe_after_scan(
        &self,
        job_id: &str,
        probe: Option<MediaProbeService>,
    ) -> Result<(), ScanJobError> {
        if self.database.find_scan_job(job_id).await?.is_none() {
            return Ok(());
        }
        let Some(probe) = probe else {
            self.database
                .skip_pending_scan_job_target_stage(job_id, "SOURCE", "PROBE")
                .await?;
            return Ok(());
        };
        let job = self
            .database
            .find_scan_job(job_id)
            .await?
            .ok_or(ScanJobError::JobNotFound)?;
        let started = Instant::now();
        match probe.probe_scan_job(job_id, &job.library_id).await {
            Ok(report) => {
                let items = report.attempted.saturating_add(report.skipped);
                let elapsed_ms = started.elapsed().as_millis();
                let details = format!(
                    r#"{{"attempted":{},"ready":{},"failed":{},"timedOut":{},"skipped":{},"elapsedMs":{},"itemsPerSecond":{}}}"#,
                    report.attempted,
                    report.ready,
                    report.failed,
                    report.timed_out,
                    report.skipped,
                    elapsed_ms,
                    throughput_per_second(items, elapsed_ms),
                );
                self.record_event(job_id, "INFO", "PROBE_COMPLETED", "媒体探测完成", &details)
                    .await;
                self.database
                    .skip_pending_scan_job_target_stage(job_id, "SOURCE", "PROBE")
                    .await?;
            }
            Err(error) => {
                tracing::warn!(job_id, %error, "scan completed but media probe failed");
                self.record_event(
                    job_id,
                    "ERROR",
                    "PROBE_FAILED",
                    "媒体探测任务失败",
                    &format!(
                        r#"{{"elapsedMs":{},"itemsPerSecond":0}}"#,
                        started.elapsed().as_millis()
                    ),
                )
                .await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_idle_backoff_grows_to_one_second_and_resets() {
        let delays = (0..5)
            .map(|round| scan_idle_batch_backoff(round).as_millis())
            .collect::<Vec<_>>();
        assert_eq!(delays, vec![250, 500, 1000, 1000, 1000]);
        // Progress resets the schedule, so the next idle round is quick again.
        assert_eq!(scan_idle_batch_backoff(0).as_millis(), 250);
    }

    #[test]
    fn classify_queued_file_change_kind_partitions_every_sidecar_type() {
        assert!(matches!(
            classify_queued_file_change_kind(Path::new("Movie/Movie.en.srt")),
            Some(QueuedFileChangeKind::ExternalSubtitle)
        ));
        assert!(matches!(
            classify_queued_file_change_kind(Path::new("Movie/Movie-mediainfo.json")),
            Some(QueuedFileChangeKind::MediaInfo)
        ));
        assert!(matches!(
            classify_queued_file_change_kind(Path::new("Movie/Movie.xml")),
            Some(QueuedFileChangeKind::Danmaku)
        ));
        for path in [
            "Movie/movie.nfo",
            "Movie/poster.jpg",
            "Movie/fanart.PNG",
            "Movie/extrafanart/1.webp",
            "Movie/Movie.edl",
        ] {
            assert!(
                matches!(
                    classify_queued_file_change_kind(Path::new(path)),
                    Some(QueuedFileChangeKind::MetadataSidecar)
                ),
                "expected metadata sidecar for {path}"
            );
        }
        assert!(classify_queued_file_change_kind(Path::new("Movie/notes.json")).is_none());
    }

    #[tokio::test]
    async fn sidecar_canonical_path_cache_reuses_root_and_parent_and_rejects_escapes()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let root = temp_dir.path().join("Movies");
        let movie_dir = root.join("Movie (2024)");
        let outside = temp_dir.path().join("outside");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::create_dir_all(&outside).await?;
        tokio::fs::write(movie_dir.join("poster.jpg"), b"poster-bytes").await?;
        tokio::fs::write(movie_dir.join("movie.nfo"), b"<movie />").await?;
        tokio::fs::write(outside.join("secret.nfo"), b"<movie />").await?;

        let mut cache = SidecarCanonicalPathCache::default();
        let poster = cache
            .safe_changed_sidecar_path(&root, Path::new("Movie (2024)/poster.jpg"), 1024)
            .await
            .ok_or("regular poster must resolve")?;
        let nfo = cache
            .safe_changed_sidecar_path(&root, Path::new("Movie (2024)/movie.nfo"), 1024)
            .await
            .ok_or("regular nfo must resolve")?;
        assert!(poster.ends_with("Movie (2024)/poster.jpg"));
        assert!(nfo.ends_with("Movie (2024)/movie.nfo"));
        assert_eq!(cache.roots.len(), 1);
        assert_eq!(cache.parents.len(), 1);

        // Size limit and parent traversal are still rejected.
        assert!(
            cache
                .safe_changed_sidecar_path(&root, Path::new("Movie (2024)/poster.jpg"), 4)
                .await
                .is_none()
        );
        assert!(
            cache
                .safe_changed_sidecar_path(&root, Path::new("../outside/secret.nfo"), 1024)
                .await
                .is_none()
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.nfo"), movie_dir.join("escape.nfo"))?;
            assert!(
                cache
                    .safe_changed_sidecar_path(&root, Path::new("Movie (2024)/escape.nfo"), 1024)
                    .await
                    .is_none(),
                "symlink escaping root must remain rejected even with cached parent directory"
            );
        }
        Ok(())
    }
}
