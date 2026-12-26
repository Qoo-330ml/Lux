//! Derived image variants for display-sized artwork.
//!
//! The media library remains read-only. Variants are generated on first use and
//! written to the config directory, keyed by the media item, indexed image content tag and
//! target width. Every failure path falls back to the original image.

use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageReader, RgbImage,
    codecs::jpeg::JpegEncoder, imageops::FilterType, metadata::Orientation,
};
use tokio::{
    sync::{Notify, Semaphore, oneshot},
    time::timeout,
};
use uuid::Uuid;

use crate::application::{
    images::ResolvedImage, metadata_paths::item_relative_directory,
    settings::ImageVariantCacheSettings,
};

pub(crate) const IMAGE_VARIANT_WIDTHS: [u32; 3] = [360, 720, 1280];
const IMAGE_VARIANT_JPEG_QUALITY: u8 = 80;
const IMAGE_VARIANT_RESPONSE_BUDGET: Duration = Duration::from_millis(300);
const IMAGE_VARIANT_GENERATION_TIMEOUT: Duration = Duration::from_secs(10);
const IMAGE_VARIANT_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
const IMAGE_VARIANT_MAX_SOURCE_BYTES: u64 = 30 * 1024 * 1024;
const IMAGE_VARIANT_MAX_PIXELS: u64 = 40_000_000;
const MAX_FAILURE_ENTRIES: usize = 4096;
const CACHE_VERSION_DIRECTORY: &str = "v1";
const LRU_HIT_COALESCE_INTERVAL: Duration = Duration::from_secs(30);
const LRU_HIT_COALESCE_MIN_ENTRIES: usize = 16;
const MAX_PENDING_EVICTION_PATHS: usize = 4_096;
const EVICTION_BATCH_SIZE: usize = 64;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct VariantKey {
    item_directory: PathBuf,
    content_tag: String,
    width: u32,
}

impl VariantKey {
    fn etag(&self) -> String {
        format!("\"{}-w{}\"", self.content_tag, self.width)
    }
}

#[derive(Clone, Debug)]
struct LruEntry {
    bytes: u64,
    last_hit: u64,
    last_touched: Instant,
}

#[derive(Default)]
struct LruIndex {
    entries: HashMap<VariantKey, LruEntry>,
    order: std::collections::BTreeMap<u64, VariantKey>,
    total_files: usize,
    total_bytes: u64,
    clock: u64,
}

impl LruIndex {
    fn record_hit(&mut self, key: &VariantKey, bytes: u64) {
        self.record_hit_at(key, bytes, Instant::now());
    }

    fn record_hit_at(&mut self, key: &VariantKey, bytes: u64, now: Instant) {
        let entry_count = self.entries.len();
        if let Some(entry) = self.entries.get_mut(key) {
            let bytes_changed = entry.bytes != bytes;
            let already_newest = entry.last_hit == self.clock;
            let recently_warm = entry_count >= LRU_HIT_COALESCE_MIN_ENTRIES
                && now.saturating_duration_since(entry.last_touched) < LRU_HIT_COALESCE_INTERVAL
                && self.clock.saturating_sub(entry.last_hit)
                    < u64::try_from(entry_count / 4).unwrap_or(u64::MAX);
            if !bytes_changed && (already_newest || recently_warm) {
                return;
            }
            self.clock = self.clock.wrapping_add(1);
            self.order.remove(&entry.last_hit);
            self.total_bytes = self
                .total_bytes
                .saturating_sub(entry.bytes)
                .saturating_add(bytes);
            entry.bytes = bytes;
            entry.last_hit = self.clock;
            entry.last_touched = now;
            self.order.insert(self.clock, key.clone());
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            key.clone(),
            LruEntry {
                bytes,
                last_hit: self.clock,
                last_touched: now,
            },
        );
        self.order.insert(self.clock, key.clone());
        self.total_files = self.total_files.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
    }

    fn eviction_candidates(
        &mut self,
        settings: &ImageVariantCacheSettings,
        keep: &VariantKey,
    ) -> Vec<VariantKey> {
        let max_files = usize::try_from(settings.max_files).unwrap_or(usize::MAX);
        let mut evicted = Vec::new();
        while self.total_files > max_files || self.total_bytes > settings.max_bytes {
            let Some((&oldest_clock, _)) = self.order.iter().find(|(_, key)| *key != keep) else {
                break;
            };
            let Some(oldest_key) = self.order.remove(&oldest_clock) else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_files = self.total_files.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
            evicted.push(oldest_key);
        }
        evicted
    }
}

struct VariantRuntimeSettings {
    settings: ImageVariantCacheSettings,
    semaphore: Arc<Semaphore>,
}

struct InflightGuard {
    inflight: Arc<Mutex<HashMap<VariantKey, Arc<Notify>>>>,
    key: VariantKey,
    notify: Arc<Notify>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.notify))
            {
                inflight.remove(&self.key);
            }
        }
        self.notify.notify_waiters();
    }
}

pub(crate) struct ImageVariantService {
    cache_root: PathBuf,
    response_budget: Duration,
    settings: RwLock<VariantRuntimeSettings>,
    initialized: AtomicBool,
    lru: Arc<Mutex<LruIndex>>,
    inflight: Arc<Mutex<HashMap<VariantKey, Arc<Notify>>>>,
    failures: Arc<Mutex<HashMap<VariantKey, Instant>>>,
    eviction_pending: Arc<Mutex<VecDeque<PathBuf>>>,
    eviction_running: Arc<AtomicBool>,
    eviction_idle: Arc<Notify>,
    generation_count: AtomicUsize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct VariantFile {
    pub(crate) path: PathBuf,
    pub(crate) content_length: u64,
    pub(crate) etag: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ImageVariantStats {
    pub(crate) files: usize,
    pub(crate) bytes: u64,
}

impl ImageVariantService {
    pub(crate) fn new(config_dir: &Path, settings: ImageVariantCacheSettings) -> Self {
        let cache_root = config_dir.join("image-cache").join(CACHE_VERSION_DIRECTORY);
        let concurrency = settings.concurrency;
        Self {
            cache_root,
            response_budget: IMAGE_VARIANT_RESPONSE_BUDGET,
            settings: RwLock::new(VariantRuntimeSettings {
                settings,
                semaphore: Arc::new(Semaphore::new(concurrency)),
            }),
            initialized: AtomicBool::new(false),
            lru: Arc::new(Mutex::new(LruIndex::default())),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            failures: Arc::new(Mutex::new(HashMap::new())),
            eviction_pending: Arc::new(Mutex::new(VecDeque::new())),
            eviction_running: Arc::new(AtomicBool::new(false)),
            eviction_idle: Arc::new(Notify::new()),
            generation_count: AtomicUsize::new(0),
        }
    }

    pub(crate) fn settings(&self) -> ImageVariantCacheSettings {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settings
            .clone()
    }

    pub(crate) fn enabled(&self) -> bool {
        self.settings().enabled
    }

    pub(crate) fn apply_settings(&self, settings: ImageVariantCacheSettings) {
        self.initialized.store(true, Ordering::Release);
        self.replace_settings(settings);
    }

    pub(crate) fn apply_initial_settings(&self, settings: ImageVariantCacheSettings) {
        if !self.initialized.swap(true, Ordering::AcqRel) {
            self.replace_settings(settings);
        }
    }

    fn replace_settings(&self, settings: ImageVariantCacheSettings) {
        let mut runtime = self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if runtime.settings.concurrency != settings.concurrency {
            runtime.semaphore = Arc::new(Semaphore::new(settings.concurrency));
        }
        runtime.settings = settings;
    }

    pub(crate) fn startup_scan(self: &Arc<Self>) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = service.scan_cache().await {
                tracing::warn!(
                    error = %error,
                    "image variant cache startup scan failed"
                );
            }
        });
    }

    pub(crate) fn stats(&self) -> ImageVariantStats {
        let lru = self
            .lru
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ImageVariantStats {
            files: lru.total_files,
            bytes: lru.total_bytes,
        }
    }

    #[cfg(test)]
    fn with_response_budget(mut self, budget: Duration) -> Self {
        self.response_budget = budget;
        self
    }

    #[cfg(test)]
    fn generation_count(&self) -> usize {
        self.generation_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    async fn wait_for_evictions(&self) {
        loop {
            let notified = self.eviction_idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let done = {
                let queue = self
                    .eviction_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                queue.is_empty() && !self.eviction_running.load(Ordering::Acquire)
            };
            if done {
                return;
            }
            notified.await;
        }
    }

    /// Computes the deterministic strong ETag (`"{content_tag}-w{width}"`) for an eligible
    /// variant without touching the filesystem or the LRU lock.
    ///
    /// Callers can compare `If-None-Match` against this value before calling
    /// [`Self::resolve_variant`] so conditional 304 responses perform zero disk I/O and zero
    /// variant-cache locking.
    pub(crate) fn deterministic_variant_etag(
        &self,
        item_id: &str,
        source: &ResolvedImage,
        width: u32,
    ) -> Option<String> {
        if !self.enabled() || !is_supported_image_type(&source.image_type) {
            return None;
        }
        if !IMAGE_VARIANT_WIDTHS.contains(&width) {
            return None;
        }
        let content_tag = valid_content_tag(source.content_tag.as_deref()?)?;
        let (source_width, source_height) = source_pixel_dimensions(source)?;
        if source_width.max(source_height) <= width {
            return None;
        }
        if source.content_length > IMAGE_VARIANT_MAX_SOURCE_BYTES {
            return None;
        }
        let _ = item_relative_directory(item_id).ok()?;
        Some(format!("\"{content_tag}-w{width}\""))
    }

    pub(crate) async fn resolve_variant(
        self: &Arc<Self>,
        item_id: &str,
        source: &ResolvedImage,
        width: u32,
    ) -> Option<VariantFile> {
        let (settings, semaphore) = {
            let runtime = self
                .settings
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (runtime.settings.clone(), Arc::clone(&runtime.semaphore))
        };

        if !settings.enabled || !is_supported_image_type(&source.image_type) {
            return None;
        }
        if !IMAGE_VARIANT_WIDTHS.contains(&width) {
            return None;
        }
        let content_tag = valid_content_tag(source.content_tag.as_deref()?)?;
        let (source_width, source_height) = source_pixel_dimensions(source)?;
        if source_width.max(source_height) <= width {
            return None;
        }
        if source.content_length > IMAGE_VARIANT_MAX_SOURCE_BYTES {
            return None;
        }

        let started = Instant::now();
        let key = VariantKey {
            item_directory: item_relative_directory(item_id).ok()?,
            content_tag,
            width,
        };
        let path = self.variant_path(&key);
        if let Some(file) = self.existing_variant(&key, &path).await {
            return Some(file);
        }
        if self.in_failure_cooldown(&key) {
            return None;
        }

        let inflight_action = {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = inflight.get(&key) {
                let mut notified = Box::pin(Arc::clone(existing).notified_owned());
                // Register in the waiter queue before releasing `inflight` so a concurrent
                // `InflightGuard::drop` cannot fire `notify_waiters()` before we start waiting.
                notified.as_mut().enable();
                Err(notified)
            } else {
                let notify = Arc::new(Notify::new());
                inflight.insert(key.clone(), Arc::clone(&notify));
                Ok(notify)
            }
        };

        let notify = match inflight_action {
            Ok(notify) => notify,
            Err(notified) => {
                let remaining_budget = self.response_budget.saturating_sub(started.elapsed());
                if timeout(remaining_budget, notified).await.is_ok() {
                    return self.existing_variant(&key, &path).await;
                }
                return None;
            }
        };

        let (sender, receiver) = oneshot::channel();
        let service = Arc::clone(self);
        let source_path = source.path.clone();
        let generation_path = path.clone();
        let etag = key.etag();
        tokio::spawn(async move {
            let guard = InflightGuard {
                inflight: Arc::clone(&service.inflight),
                key: key.clone(),
                notify,
            };
            let result = if let Some(existing) =
                service.existing_variant(&key, &generation_path).await
            {
                Ok(existing.content_length)
            } else {
                service
                    .generate_for_key(&key, &source_path, &generation_path, semaphore, &settings)
                    .await
            };
            if result.is_err() {
                service.record_failure(&key);
            }
            drop(guard);
            let _ = sender.send(result);
        });

        let remaining_budget = self.response_budget.saturating_sub(started.elapsed());
        match timeout(remaining_budget, receiver).await {
            Ok(Ok(Ok(content_length))) => Some(VariantFile {
                path,
                content_length,
                etag,
            }),
            Ok(Ok(Err(error))) => {
                tracing::debug!(
                    item_id,
                    image_type = %source.image_type,
                    width,
                    error = %error,
                    "image variant generation fell back to the original image"
                );
                None
            }
            _ => None,
        }
    }

    async fn generate_for_key(
        &self,
        key: &VariantKey,
        source_path: &Path,
        target_path: &Path,
        semaphore: Arc<Semaphore>,
        settings: &ImageVariantCacheSettings,
    ) -> Result<u64, VariantGenerationError> {
        let permit = timeout(IMAGE_VARIANT_GENERATION_TIMEOUT, semaphore.acquire())
            .await
            .map_err(|_| VariantGenerationError::QueueTimeout)?
            .map_err(|_| VariantGenerationError::QueueClosed)?;
        let started = Instant::now();
        let source_path = source_path.to_path_buf();
        let target_path = target_path.to_path_buf();
        let generation_target = target_path.clone();
        let width = key.width;
        let generation = tokio::task::spawn_blocking(move || {
            generate_variant_blocking(&source_path, &generation_target, width)
        });
        let result = match timeout(IMAGE_VARIANT_GENERATION_TIMEOUT, generation).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(VariantGenerationError::Join),
            Err(_) => Err(VariantGenerationError::Timeout),
        };
        drop(permit);
        let content_length = result?;
        self.generation_count.fetch_add(1, Ordering::AcqRel);
        self.record_hit(key, content_length, &target_path, settings);
        tracing::debug!(
            width = key.width,
            elapsed_ms = started.elapsed().as_millis(),
            bytes = content_length,
            "generated image variant"
        );
        Ok(content_length)
    }

    async fn existing_variant(&self, key: &VariantKey, path: &Path) -> Option<VariantFile> {
        let metadata = tokio::fs::metadata(path).await.ok()?;
        if !metadata.is_file() {
            return None;
        }
        if metadata.len() == 0 {
            let _ = tokio::fs::remove_file(path).await;
            return None;
        }
        let settings = self.settings();
        self.record_hit(key, metadata.len(), path, &settings);
        Some(VariantFile {
            path: path.to_path_buf(),
            content_length: metadata.len(),
            etag: key.etag(),
        })
    }

    fn record_hit(
        &self,
        key: &VariantKey,
        bytes: u64,
        path: &Path,
        settings: &ImageVariantCacheSettings,
    ) {
        let evicted = {
            let mut lru = self
                .lru
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            lru.record_hit(key, bytes);
            lru.eviction_candidates(settings, key)
        };
        if evicted.is_empty() {
            return;
        }
        let evicted_paths = evicted
            .into_iter()
            .map(|evicted_key| self.variant_path(&evicted_key))
            .filter(|evicted_path| evicted_path != path)
            .collect::<Vec<_>>();
        self.enqueue_evictions(evicted_paths);
    }

    fn enqueue_evictions(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        {
            let mut pending = self
                .eviction_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for path in paths {
                if pending.len() >= MAX_PENDING_EVICTION_PATHS {
                    break;
                }
                pending.push_back(path);
            }
        }
        self.ensure_eviction_worker();
    }

    fn ensure_eviction_worker(&self) {
        if self
            .eviction_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.eviction_running.store(false, Ordering::Release);
            return;
        };
        let pending = Arc::clone(&self.eviction_pending);
        let running = Arc::clone(&self.eviction_running);
        let idle = Arc::clone(&self.eviction_idle);
        handle.spawn(async move {
            loop {
                let batch = {
                    let mut queue = pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut batch = Vec::with_capacity(queue.len().min(EVICTION_BATCH_SIZE));
                    for _ in 0..EVICTION_BATCH_SIZE {
                        let Some(path) = queue.pop_front() else {
                            break;
                        };
                        batch.push(path);
                    }
                    if batch.is_empty() {
                        running.store(false, Ordering::Release);
                        idle.notify_waiters();
                        break;
                    }
                    batch
                };
                let _ = tokio::task::spawn_blocking(move || {
                    for path in batch {
                        let _ = std::fs::remove_file(path);
                    }
                })
                .await;
            }
        });
    }

    fn in_failure_cooldown(&self, key: &VariantKey) -> bool {
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(failed_at) = failures.get(key).copied() else {
            return false;
        };
        if failed_at.elapsed() < IMAGE_VARIANT_FAILURE_COOLDOWN {
            return true;
        }
        failures.remove(key);
        false
    }

    fn record_failure(&self, key: &VariantKey) {
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if failures.len() >= MAX_FAILURE_ENTRIES {
            failures.clear();
        }
        failures.insert(key.clone(), Instant::now());
    }

    fn variant_path(&self, key: &VariantKey) -> PathBuf {
        self.cache_root
            .join(&key.item_directory)
            .join(format!("{}-w{}.jpg", key.content_tag, key.width))
    }

    async fn scan_cache(self: &Arc<Self>) -> std::io::Result<()> {
        let settings = self.settings();
        let mut scanned = Vec::new();
        if tokio::fs::symlink_metadata(&self.cache_root)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            let mut shards = tokio::fs::read_dir(&self.cache_root).await?;
            while let Some(shard) = shards.next_entry().await? {
                let shard_name = shard.file_name();
                let shard_name = shard_name.to_string_lossy();
                if !shard.file_type().await?.is_dir()
                    || shard_name.len() != 2
                    || !shard_name
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    continue;
                }
                let mut items = tokio::fs::read_dir(shard.path()).await?;
                while let Some(item) = items.next_entry().await? {
                    let name = item.file_name();
                    let name = name.to_string_lossy();
                    let file_type = item.file_type().await?;
                    if file_type.is_file() {
                        // Old flat variants are disposable and cannot be mapped back to an item.
                        let legacy_variant = variant_file_parts(&name)
                            .is_some_and(|(tag, _)| tag[..2] == *shard_name);
                        if legacy_variant || is_temporary_file(&name) {
                            tokio::fs::remove_file(item.path()).await?;
                        }
                        continue;
                    }
                    let Ok(item_directory) = item_relative_directory(&name) else {
                        continue;
                    };
                    if !file_type.is_dir() || item.path() != self.cache_root.join(&item_directory) {
                        continue;
                    }
                    let mut files = tokio::fs::read_dir(item.path()).await?;
                    while let Some(entry) = files.next_entry().await? {
                        if !entry.file_type().await?.is_file() {
                            continue;
                        }
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if is_temporary_file(&name) {
                            tokio::fs::remove_file(entry.path()).await?;
                            continue;
                        }
                        let Some((content_tag, width)) = variant_file_parts(&name) else {
                            continue;
                        };
                        let metadata = match entry.metadata().await {
                            Ok(metadata) => metadata,
                            Err(_) => continue,
                        };
                        if metadata.len() == 0 {
                            tokio::fs::remove_file(entry.path()).await?;
                            continue;
                        }
                        let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
                        let key = VariantKey {
                            item_directory: item_directory.clone(),
                            content_tag,
                            width,
                        };
                        scanned.push((modified, key, metadata.len()));
                    }
                }
            }
        }
        scanned.sort_by_key(|(modified, _, _)| *modified);
        let evicted = {
            let mut lru = self
                .lru
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (_, key, bytes) in &scanned {
                lru.record_hit(key, *bytes);
            }
            lru.eviction_candidates(
                &settings,
                &VariantKey {
                    item_directory: PathBuf::new(),
                    content_tag: String::new(),
                    width: 0,
                },
            )
        };
        for key in evicted {
            let _ = tokio::fs::remove_file(self.variant_path(&key)).await;
        }
        let stats = self.stats();
        tracing::info!(
            files = stats.files,
            bytes = stats.bytes,
            "image variant cache scan completed"
        );
        Ok(())
    }
}

fn is_supported_image_type(image_type: &str) -> bool {
    matches!(image_type, "POSTER" | "THUMB" | "FANART")
}

/// How an image endpoint asked for a derived variant.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ImageVariantRequest {
    /// The response keeps the stored image bytes.
    #[default]
    Original,
    /// Exact long-edge width requested by the Lux Web API (`w=360|720|1280`).
    Width(u32),
    /// Display box an Emby client scales the artwork into; the tier comes from the source size
    /// through [`variant_width_for_display_size`].
    DisplaySize {
        width: Option<u32>,
        height: Option<u32>,
    },
}

impl ImageVariantRequest {
    /// Cached variant width for this request, or `None` when the original bytes are served.
    ///
    /// `source` is the resolved source size, which the display-box form needs and the Web API
    /// form ignores.
    pub(crate) fn variant_width(self, source: Option<(u32, u32)>) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::Width(width) => Some(width),
            Self::DisplaySize { width, height } => {
                let (source_width, source_height) = source?;
                variant_width_for_display_size(width, height, source_width, source_height)
            }
        }
    }
}

/// Why an image request has to keep the stored bytes instead of a cached variant.
///
/// The variant cache is opaque JPEG without overlays, so the objections a client can raise are
/// bounded and each one maps to one stable label in the Emby diagnostic log (LUX-882).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OriginalImageReason {
    /// The client sent no usable size hint.
    NoSizeHint,
    /// The client asked for a format the JPEG-only cache cannot carry.
    NonJpegFormat,
    /// The client asked for an overlay (played indicator, blur, progress) baked into the image.
    Overlay,
    /// The image row carries no usable pixel size, so a display box cannot map onto a tier.
    SourceSizeUnknown,
    /// The needed long edge is not smaller than the source or is above the largest tier.
    NeedsOriginal,
    /// A tier was picked but the cache could not answer: switched off, unsupported image type,
    /// generation in flight or cooling down after a failure, or a cache file that disappeared.
    VariantUnavailable,
}

impl OriginalImageReason {
    /// Stable label for the diagnostic log; these names are the documented RUST_LOG contract.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoSizeHint => "no_size_hint",
            Self::NonJpegFormat => "non_jpeg_format",
            Self::Overlay => "overlay",
            Self::SourceSizeUnknown => "source_size_unknown",
            Self::NeedsOriginal => "needs_original",
            Self::VariantUnavailable => "variant_unavailable",
        }
    }
}

/// What one image request is served from: a cached tier, or the stored bytes plus the reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImageVariantSelection {
    Variant(u32),
    Original(OriginalImageReason),
}

impl ImageVariantSelection {
    pub(crate) const fn variant_width(self) -> Option<u32> {
        match self {
            Self::Variant(width) => Some(width),
            Self::Original(_) => None,
        }
    }

    pub(crate) const fn original_reason(self) -> Option<OriginalImageReason> {
        match self {
            Self::Variant(_) => None,
            Self::Original(reason) => Some(reason),
        }
    }

    pub(crate) const fn is_variant(self) -> bool {
        matches!(self, Self::Variant(_))
    }
}

/// How an image endpoint wants the stored image served, plus the objections an Emby image URL can
/// raise against the JPEG-only variant cache.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ImageVariantIntent {
    request: ImageVariantRequest,
    overlay: bool,
    non_jpeg_format: bool,
}

impl ImageVariantIntent {
    /// Lux Web API request: an exact tier width, or the original when no width was asked for.
    pub(crate) const fn exact(request: ImageVariantRequest) -> Self {
        Self {
            request,
            overlay: false,
            non_jpeg_format: false,
        }
    }

    /// Emby image URL request: the parsed display box plus the overlay / format objections.
    pub(crate) const fn display(
        request: ImageVariantRequest,
        overlay: bool,
        non_jpeg_format: bool,
    ) -> Self {
        Self {
            request,
            overlay,
            non_jpeg_format,
        }
    }

    /// True when this request might select a derived variant (before resolving source dimensions).
    pub(crate) const fn may_select_variant(self) -> bool {
        !self.overlay
            && !self.non_jpeg_format
            && !matches!(self.request, ImageVariantRequest::Original)
    }

    /// Tier this request can be served from, or the reason it keeps the stored image.
    ///
    /// Pure: it depends only on the request shape and the resolved source size, and the precedence
    /// matches the serving path, so a reported reason always describes the bytes that went out.
    /// Overlay and non-JPEG formats rule the cache out before the size hints; the display-box form
    /// then needs a known source size and a needed long edge the tiers cover.
    pub(crate) fn selection(self, source: Option<(u32, u32)>) -> ImageVariantSelection {
        if self.overlay {
            return ImageVariantSelection::Original(OriginalImageReason::Overlay);
        }
        if self.non_jpeg_format {
            return ImageVariantSelection::Original(OriginalImageReason::NonJpegFormat);
        }
        match self.request {
            ImageVariantRequest::Original => {
                ImageVariantSelection::Original(OriginalImageReason::NoSizeHint)
            }
            ImageVariantRequest::Width(width) => ImageVariantSelection::Variant(width),
            ImageVariantRequest::DisplaySize { .. } => {
                let Some((source_width, source_height)) = source else {
                    return ImageVariantSelection::Original(OriginalImageReason::SourceSizeUnknown);
                };
                match self
                    .request
                    .variant_width(Some((source_width, source_height)))
                {
                    Some(width) => ImageVariantSelection::Variant(width),
                    None => ImageVariantSelection::Original(OriginalImageReason::NeedsOriginal),
                }
            }
        }
    }
}

/// Known dimensions of a resolved image as unsigned pixels, or `None` when the image row carries
/// no usable size.
pub(crate) fn source_pixel_dimensions(source: &ResolvedImage) -> Option<(u32, u32)> {
    let (width, height) = (source.width?, source.height?);
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
}

/// Chooses the cached variant width for a client that scales the artwork into a
/// `maxWidth` × `maxHeight` box, as Emby clients do.
///
/// The client keeps the aspect ratio, so the scale factor is the tighter of the two hints and
/// the long edge it ends up needing is `source_long_edge × scale`. The result is the smallest
/// tier whose long edge still covers that size (a tier never upscales: a client asking for a
/// long edge at or above `max(source_width, source_height)` gets the original). `None` means
/// "serve the original": no usable hint, an unknown source size, or a needed long edge above
/// the largest tier.
///
/// `source_width` / `source_height` are the stored image dimensions, which come from the file
/// header, while variant generation applies the EXIF orientation before resizing and the
/// orientation is only known once the source is decoded (never on this request path). Both
/// readings of the stored pair are therefore covered and the larger needed long edge wins: a
/// source whose EXIF orientation swaps the axes can never be served from a tier that is too
/// small for what the client renders.
pub(crate) fn variant_width_for_display_size(
    requested_width: Option<u32>,
    requested_height: Option<u32>,
    source_width: u32,
    source_height: u32,
) -> Option<u32> {
    if source_width == 0 || source_height == 0 {
        return None;
    }
    let source_long_edge = u64::from(source_width.max(source_height));
    // `max(sw, sh)` is orientation invariant, so only the hint conversion can change.
    let needed = [(source_width, source_height), (source_height, source_width)]
        .into_iter()
        .filter_map(|(width, height)| {
            needed_long_edge(
                requested_width,
                requested_height,
                source_long_edge,
                width,
                height,
            )
        })
        .max()?;
    if needed >= source_long_edge {
        return None;
    }
    if needed > u64::from(*IMAGE_VARIANT_WIDTHS.last()?) {
        return None;
    }
    IMAGE_VARIANT_WIDTHS
        .into_iter()
        .find(|width| u64::from(*width) >= needed)
        .filter(|width| u64::from(*width) < source_long_edge)
}

/// Long edge one scaling of the client box needs for a single orientation reading, or `None`
/// when neither hint carries a usable value.
fn needed_long_edge(
    requested_width: Option<u32>,
    requested_height: Option<u32>,
    source_long_edge: u64,
    source_width: u32,
    source_height: u32,
) -> Option<u64> {
    let by_width = requested_width
        .filter(|requested| *requested > 0)
        .map(|requested| scaled_long_edge(requested, source_long_edge, source_width));
    let by_height = requested_height
        .filter(|requested| *requested > 0)
        .map(|requested| scaled_long_edge(requested, source_long_edge, source_height));
    match (by_width, by_height) {
        // Both hints describe the same box, so the smaller needed long edge is the one the
        // client actually renders.
        (Some(by_width), Some(by_height)) => Some(by_width.min(by_height)),
        (Some(needed), None) | (None, Some(needed)) => Some(needed),
        (None, None) => None,
    }
}

/// Long edge the client renders after scaling `requested` onto `source_edge`, rounded up so a
/// hint one pixel below a tier boundary still reaches that tier.
fn scaled_long_edge(requested: u32, source_long_edge: u64, source_edge: u32) -> u64 {
    source_long_edge
        .saturating_mul(u64::from(requested))
        .div_ceil(u64::from(source_edge))
}

fn valid_content_tag(value: &str) -> Option<String> {
    (value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then(|| value.to_owned())
}

fn is_temporary_file(name: &str) -> bool {
    name.starts_with(".lux-") && name.ends_with(".tmp")
}

fn variant_file_parts(name: &str) -> Option<(String, u32)> {
    let (content_tag, width) = name.split_once("-w")?;
    let width = width.strip_suffix(".jpg")?.parse::<u32>().ok()?;
    if !IMAGE_VARIANT_WIDTHS.contains(&width) {
        return None;
    }
    Some((valid_content_tag(content_tag)?, width))
}

#[derive(Debug)]
enum VariantGenerationError {
    QueueTimeout,
    QueueClosed,
    Timeout,
    Join,
    SourceTooLarge,
    Decode,
    NoResize,
    TooManyPixels,
    Encode,
    Write,
}

impl_display_error! {
    VariantGenerationError {
        Self::QueueTimeout => "variant generation queue timed out";
        Self::QueueClosed => "variant generation queue closed";
        Self::Timeout => "variant generation timed out";
        Self::Join => "variant generation task failed";
        Self::SourceTooLarge => "source image exceeds variant limits";
        Self::Decode => "source image could not be decoded";
        Self::NoResize => "source image is already within the target size";
        Self::TooManyPixels => "source image has too many pixels";
        Self::Encode => "variant encoding failed";
        Self::Write => "variant cache write failed";
    }
}

/// Validates decoded dimensions before any pixel data is allocated.
fn check_variant_dimensions(
    (width, height): (u32, u32),
) -> Result<(u32, u32), VariantGenerationError> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 {
        return Err(VariantGenerationError::Decode);
    }
    if pixels > IMAGE_VARIANT_MAX_PIXELS {
        return Err(VariantGenerationError::TooManyPixels);
    }
    Ok((width, height))
}

fn resize_dimensions_preserving_aspect(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let wratio = f64::from(max_edge) / f64::from(width);
    let hratio = f64::from(max_edge) / f64::from(height);
    let ratio = wratio.min(hratio);
    let nw = ((f64::from(width) * ratio).round() as u64).max(1);
    let nh = ((f64::from(height) * ratio).round() as u64).max(1);
    if nw > u64::from(u32::MAX) {
        let ratio = f64::from(u32::MAX) / f64::from(width);
        (
            u32::MAX,
            ((f64::from(height) * ratio).round() as u32).max(1),
        )
    } else if nh > u64::from(u32::MAX) {
        let ratio = f64::from(u32::MAX) / f64::from(height);
        (((f64::from(width) * ratio).round() as u32).max(1), u32::MAX)
    } else {
        (nw as u32, nh as u32)
    }
}

fn resize_filter_for_downscale(source_long_edge: u32, target_long_edge: u32) -> FilterType {
    if u64::from(source_long_edge) > u64::from(target_long_edge).saturating_mul(2) {
        FilterType::Triangle
    } else {
        FilterType::CatmullRom
    }
}

/// Resizes `image` into an RGB8 buffer bounded by `target_width` on its long edge.
///
/// Opaque `Rgb8` inputs (nearly all decoded JPEGs) resize directly on 3-channel pixels instead of
/// going through `DynamicImage::resize`'s `Rgb8 -> Rgba8 -> Rgb8` conversion.
fn resize_to_rgb8(image: DynamicImage, target_width: u32) -> RgbImage {
    let (src_w, src_h) = (image.width(), image.height());
    let (dst_w, dst_h) = resize_dimensions_preserving_aspect(src_w, src_h, target_width);
    let filter = resize_filter_for_downscale(src_w.max(src_h), target_width);
    match image {
        DynamicImage::ImageRgb8(rgb) => image::imageops::resize(&rgb, dst_w, dst_h, filter),
        DynamicImage::ImageLuma8(gray) => {
            DynamicImage::ImageLuma8(image::imageops::resize(&gray, dst_w, dst_h, filter))
                .into_rgb8()
        }
        DynamicImage::ImageRgba8(rgba) => {
            DynamicImage::ImageRgba8(image::imageops::resize(&rgba, dst_w, dst_h, filter))
                .into_rgb8()
        }
        other => other.resize(target_width, target_width, filter).into_rgb8(),
    }
}

fn generate_variant_blocking(
    source_path: &Path,
    target_path: &Path,
    target_width: u32,
) -> Result<u64, VariantGenerationError> {
    let metadata = std::fs::metadata(source_path).map_err(|_| VariantGenerationError::Write)?;
    if !metadata.is_file() || metadata.len() > IMAGE_VARIANT_MAX_SOURCE_BYTES {
        return Err(VariantGenerationError::SourceTooLarge);
    }
    let bytes = std::fs::read(source_path).map_err(|_| VariantGenerationError::Decode)?;
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| VariantGenerationError::Decode)?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| VariantGenerationError::Decode)?;
    // Reject oversized or already-small images from their header and cap the decoder allocation
    // before any pixel data is materialized; max(width, height) is invariant across all EXIF
    // orientations, so sources within target_width skip pixel decoding completely.
    let (width, height) = check_variant_dimensions(decoder.dimensions())?;
    if width.max(height) <= target_width {
        return Err(VariantGenerationError::NoResize);
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(IMAGE_VARIANT_MAX_PIXELS.saturating_mul(4));
    decoder
        .set_limits(limits)
        .map_err(|_| VariantGenerationError::Decode)?;
    let mut image =
        DynamicImage::from_decoder(decoder).map_err(|_| VariantGenerationError::Decode)?;
    image.apply_orientation(orientation);
    let rgb = resize_to_rgb8(image, target_width);
    let mut encoded = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut encoded, IMAGE_VARIANT_JPEG_QUALITY);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| VariantGenerationError::Encode)?;

    let parent = target_path.parent().ok_or(VariantGenerationError::Write)?;
    std::fs::create_dir_all(parent).map_err(|_| VariantGenerationError::Write)?;
    let temporary = parent.join(format!(".lux-{}.tmp", Uuid::new_v4()));
    let write_result = (|| -> std::io::Result<()> {
        std::fs::write(&temporary, &encoded)?;
        std::fs::rename(&temporary, target_path)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary);
        return Err(VariantGenerationError::Write);
    }
    Ok(encoded.len() as u64)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use image::{ImageFormat, Rgb, RgbImage};

    use super::*;

    fn settings(enabled: bool) -> ImageVariantCacheSettings {
        ImageVariantCacheSettings {
            enabled,
            max_files: 100,
            max_bytes: 64 * 1024 * 1024,
            concurrency: 2,
        }
    }

    fn service(dir: &Path, settings: ImageVariantCacheSettings) -> Arc<ImageVariantService> {
        // Debug builds encode far slower than release builds, so tests wait for
        // the background generation instead of asserting on the 300 ms budget.
        Arc::new(
            ImageVariantService::new(dir, settings).with_response_budget(Duration::from_secs(30)),
        )
    }

    fn write_jpeg(path: &Path, width: u32, height: u32) {
        let image = RgbImage::from_pixel(width, height, Rgb([20, 40, 80]));
        image.save(path).expect("test jpeg should be written");
    }

    fn source(path: PathBuf, width: u32, height: u32, content_tag: String) -> ResolvedImage {
        let content_length = fs::metadata(&path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        ResolvedImage {
            id: "item".to_owned(),
            image_type: "POSTER".to_owned(),
            path,
            content_type: "image/jpeg",
            content_length,
            etag: "\"original\"".to_owned(),
            content_tag: Some(content_tag),
            width: Some(i64::from(width)),
            height: Some(i64::from(height)),
        }
    }

    #[test]
    fn variant_request_forms_resolve_to_a_tier_or_the_original() {
        assert_eq!(
            ImageVariantRequest::Original.variant_width(Some((1600, 2400))),
            None
        );
        // The Web API width is exact and does not need the source size.
        assert_eq!(
            ImageVariantRequest::Width(720).variant_width(None),
            Some(720)
        );
        assert_eq!(
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: None
            }
            .variant_width(Some((1600, 2400))),
            Some(720)
        );
        // Without a known source size a display box cannot be mapped onto a tier.
        assert_eq!(
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: None
            }
            .variant_width(None),
            None
        );
    }

    #[test]
    fn variant_intent_reports_why_the_stored_image_is_served() {
        assert_eq!(
            ImageVariantIntent::exact(ImageVariantRequest::Original).selection(Some((1600, 2400))),
            ImageVariantSelection::Original(OriginalImageReason::NoSizeHint)
        );
        // The Web API width is exact and does not need the source size.
        assert_eq!(
            ImageVariantIntent::exact(ImageVariantRequest::Width(720)).selection(None),
            ImageVariantSelection::Variant(720)
        );
        let display = |width, height| {
            ImageVariantIntent::display(
                ImageVariantRequest::DisplaySize { width, height },
                false,
                false,
            )
        };
        // A 300 px wide 2:3 poster needs a 450 px long edge, which the 720 tier covers.
        assert_eq!(
            display(Some(300), None).selection(Some((1600, 2400))),
            ImageVariantSelection::Variant(720)
        );
        // Without a stored source size a display box cannot be mapped onto a tier.
        assert_eq!(
            display(Some(300), None).selection(None),
            ImageVariantSelection::Original(OriginalImageReason::SourceSizeUnknown)
        );
        // A client box whose needed long edge is not smaller than the source keeps it.
        assert_eq!(
            display(Some(1600), None).selection(Some((1600, 2400))),
            ImageVariantSelection::Original(OriginalImageReason::NeedsOriginal)
        );
        // A source already smaller than the smallest tier is never upscaled.
        assert_eq!(
            display(Some(50), None).selection(Some((80, 120))),
            ImageVariantSelection::Original(OriginalImageReason::NeedsOriginal)
        );
    }

    #[test]
    fn overlay_and_format_objections_win_over_the_size_hints() {
        let overlay = ImageVariantIntent::display(
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: None,
            },
            true,
            false,
        );
        assert_eq!(
            overlay.selection(Some((1600, 2400))),
            ImageVariantSelection::Original(OriginalImageReason::Overlay)
        );
        let non_jpeg = ImageVariantIntent::display(
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: None,
            },
            false,
            true,
        );
        assert_eq!(
            non_jpeg.selection(Some((1600, 2400))),
            ImageVariantSelection::Original(OriginalImageReason::NonJpegFormat)
        );
        // Overlay and format can both be set; the log reports the overlay first.
        let both = ImageVariantIntent::display(
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: None,
            },
            true,
            true,
        );
        assert_eq!(
            both.selection(Some((1600, 2400))),
            ImageVariantSelection::Original(OriginalImageReason::Overlay)
        );
        // The objections also win over the absence of a size hint.
        assert_eq!(
            overlay.selection(None),
            ImageVariantSelection::Original(OriginalImageReason::Overlay)
        );
    }

    #[test]
    fn original_reasons_map_to_stable_log_labels() {
        let labels = [
            (OriginalImageReason::NoSizeHint, "no_size_hint"),
            (OriginalImageReason::NonJpegFormat, "non_jpeg_format"),
            (OriginalImageReason::Overlay, "overlay"),
            (
                OriginalImageReason::SourceSizeUnknown,
                "source_size_unknown",
            ),
            (OriginalImageReason::NeedsOriginal, "needs_original"),
            (
                OriginalImageReason::VariantUnavailable,
                "variant_unavailable",
            ),
        ];
        for (reason, label) in labels {
            assert_eq!(reason.as_str(), label);
        }
        assert_eq!(
            ImageVariantSelection::Variant(720).variant_width(),
            Some(720)
        );
        assert_eq!(
            ImageVariantSelection::Original(OriginalImageReason::Overlay).original_reason(),
            Some(OriginalImageReason::Overlay)
        );
        assert!(ImageVariantSelection::Variant(360).is_variant());
        assert!(
            !ImageVariantSelection::Variant(360)
                .original_reason()
                .is_some()
        );
    }

    #[test]
    fn display_box_selects_the_smallest_covering_tier() {
        // A 2:3 poster asking for a 300 px wide thumbnail needs a 450 px long edge.
        assert_eq!(
            variant_width_for_display_size(Some(300), None, 1000, 1500),
            Some(720)
        );
        // 16:9 fanart constrained by height: 1920 × 200 / 1080 ≈ 355.6 px → next tier 360.
        assert_eq!(
            variant_width_for_display_size(None, Some(200), 1920, 1080),
            Some(360)
        );
        // Both hints describe one box, so the tighter one wins: a 1600×2400 poster in an
        // 800×400 box needs a 1200 px long edge by width and 400 px by height; the client only
        // ever sees the 400 px height, so the 720 tier is enough.
        assert_eq!(
            variant_width_for_display_size(Some(800), Some(400), 1600, 2400),
            Some(720)
        );
    }

    #[test]
    fn display_box_scales_the_long_edge_from_either_hint() {
        // 1600×2400 at 800 px wide → 1200 px long edge → 1280.
        assert_eq!(
            variant_width_for_display_size(Some(800), None, 1600, 2400),
            Some(1280)
        );
        // 1600×2400 at 300 px high: the unrotated reading needs a 300 px long edge, but the
        // rotated 2400×1600 reading needs 450 px, and the orientation is unknown here, so the
        // coarser 720 tier is kept.
        assert_eq!(
            variant_width_for_display_size(None, Some(300), 1600, 2400),
            Some(720)
        );
        // A width hint on the short stored edge reads the same in both orientations.
        assert_eq!(
            variant_width_for_display_size(Some(200), None, 1600, 2400),
            Some(360)
        );
        // Ceiling rounding: 1500 × 299 / 1000 = 448.5 → 449 px → 720.
        assert_eq!(
            variant_width_for_display_size(Some(299), None, 1000, 1500),
            Some(720)
        );
        // An exact tier boundary stays on that tier.
        assert_eq!(
            variant_width_for_display_size(Some(240), None, 1000, 1500),
            Some(360)
        );
    }

    #[test]
    fn display_box_covers_both_exif_orientations() {
        // The stored 2400×1600 comes from the file header; the variant pipeline applies the EXIF
        // orientation before resizing, so the rendered artwork may be 1600×2400. A 1000 px wide
        // client box then needs a 1500 px long edge, which no tier covers: serve the original
        // instead of the 1280 tier an unrotated reading would pick.
        assert_eq!(
            variant_width_for_display_size(Some(1000), None, 2400, 1600),
            None
        );
        // A rotated 2400×1600 poster rendered at 600 px wide needs 900 px, so the rotated
        // reading forces the coarser 1280 tier.
        assert_eq!(
            variant_width_for_display_size(Some(600), None, 2400, 1600),
            Some(1280)
        );
        // Square sources read the same in both orientations.
        assert_eq!(
            variant_width_for_display_size(Some(300), None, 1000, 1000),
            Some(360)
        );
    }

    #[test]
    fn display_box_above_the_largest_tier_or_already_covered_keeps_the_original() {
        // 1000 px wide on a 2:3 poster needs a 1500 px long edge, above 1280.
        assert_eq!(
            variant_width_for_display_size(Some(1000), None, 4000, 6000),
            None
        );
        // The original is already smaller than the smallest tier.
        assert_eq!(
            variant_width_for_display_size(Some(300), None, 300, 200),
            None
        );
        // Asking for the original size must not upsample into a tier.
        assert_eq!(
            variant_width_for_display_size(Some(1000), None, 1000, 1500),
            None
        );
        // The covering tier is larger than the original, so no variant is smaller.
        assert_eq!(
            variant_width_for_display_size(Some(250), None, 400, 600),
            None
        );
    }

    #[test]
    fn display_box_without_usable_hints_or_source_size_keeps_the_original() {
        assert_eq!(variant_width_for_display_size(None, None, 1600, 2400), None);
        assert_eq!(
            variant_width_for_display_size(Some(0), Some(0), 1600, 2400),
            None
        );
        assert_eq!(
            variant_width_for_display_size(Some(300), None, 0, 1500),
            None
        );
        assert_eq!(
            variant_width_for_display_size(None, Some(300), 1600, 0),
            None
        );
    }

    #[test]
    fn oversized_dimensions_are_rejected_before_decoding() {
        assert!(matches!(
            check_variant_dimensions((0, 120)),
            Err(VariantGenerationError::Decode)
        ));
        assert!(matches!(
            check_variant_dimensions((8_000, 6_000)),
            Err(VariantGenerationError::TooManyPixels)
        ));
        assert_eq!(
            check_variant_dimensions((1_920, 1_080)).expect("supported dimensions"),
            (1_920, 1_080)
        );
    }

    #[tokio::test]
    async fn generates_a_bounded_variant_and_keeps_aspect_ratio() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("poster.jpg");
        write_jpeg(&source_path, 1536, 1024);
        let cache = temp.path().join("config");
        let service = service(&cache, settings(true));
        let image = source(source_path, 1536, 1024, "a".repeat(64));
        let variant = service.resolve_variant("media-item", &image, 360).await;
        let variant = variant.expect("variant should be generated");
        let metadata_directory =
            crate::application::metadata_paths::library_item_directory(&cache, "media-item")
                .expect("metadata directory");
        let relative = metadata_directory
            .strip_prefix(cache.join("metadata/library"))
            .expect("relative item directory");
        assert_eq!(
            variant.path,
            cache
                .join("image-cache/v1")
                .join(relative)
                .join(format!("{}-w360.jpg", "a".repeat(64)))
        );
        let (width, height) = image::image_dimensions(&variant.path).expect("variant dimensions");
        assert_eq!(width, 360);
        assert!(height.abs_diff(240) <= 1);
        assert_eq!(variant.etag, format!("\"{}-w360\"", "a".repeat(64)));
    }

    #[tokio::test]
    async fn refuses_to_upscale_small_sources() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("small.jpg");
        write_jpeg(&source_path, 300, 200);
        let service = service(&temp.path().join("config"), settings(true));
        let image = source(source_path, 300, 200, "b".repeat(64));
        assert!(
            service
                .resolve_variant("media-item", &image, 360)
                .await
                .is_none()
        );
        assert_eq!(service.generation_count(), 0);
    }

    #[tokio::test]
    async fn concurrent_requests_generate_the_same_key_once() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("poster.jpg");
        write_jpeg(&source_path, 1024, 1536);
        let service = service(&temp.path().join("config"), settings(true));
        let image = Arc::new(source(source_path, 1024, 1536, "c".repeat(64)));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let service = Arc::clone(&service);
            let image = Arc::clone(&image);
            tasks.push(tokio::spawn(async move {
                service
                    .resolve_variant("media-item", &image, 360)
                    .await
                    .is_some()
            }));
        }
        for task in tasks {
            let _ = task.await.expect("task");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(service.generation_count(), 1);
    }

    #[tokio::test]
    async fn concurrent_requests_coalesce_and_both_receive_generated_variant() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("poster.jpg");
        write_jpeg(&source_path, 1024, 1536);
        let mut cfg = settings(true);
        cfg.concurrency = 1;
        let service = Arc::new(
            ImageVariantService::new(&temp.path().join("config"), cfg)
                .with_response_budget(Duration::from_secs(5)),
        );
        let image = Arc::new(source(source_path, 1024, 1536, "9".repeat(64)));

        // Hold the sole generation permit so the first caller is guaranteed to stay in-flight
        // while the second caller joins and registers on the coalescing Notify.
        let semaphore = {
            let runtime = service
                .settings
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(&runtime.semaphore)
        };
        let permit = semaphore.acquire_owned().await.expect("permit");

        let first_service = Arc::clone(&service);
        let first_image = Arc::clone(&image);
        let first_task = tokio::spawn(async move {
            first_service
                .resolve_variant("media-item", &first_image, 360)
                .await
        });

        // Wait until the first caller has registered its in-flight key.
        let deadline = Instant::now() + Duration::from_secs(2);
        while service
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
        {
            assert!(
                Instant::now() < deadline,
                "first caller never entered inflight"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let second_service = Arc::clone(&service);
        let second_image = Arc::clone(&image);
        let second_task = tokio::spawn(async move {
            second_service
                .resolve_variant("media-item", &second_image, 360)
                .await
        });

        // Give the second caller a moment to enter `notified.await`, then release generation.
        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(permit);

        let first = first_task
            .await
            .expect("first task")
            .expect("first caller should receive generated variant");
        let second = second_task
            .await
            .expect("second task")
            .expect("coalesced caller should receive generated variant");

        assert_eq!(first, second);
        assert_eq!(service.generation_count(), 1);
        assert!(
            service
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );
    }

    #[tokio::test]
    async fn fails_closed_for_corrupt_sources_and_does_not_retry_immediately() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("broken.jpg");
        fs::write(&source_path, b"not an image").expect("broken fixture");
        let service = service(&temp.path().join("config"), settings(true));
        let image = source(source_path, 1024, 1536, "d".repeat(64));
        assert!(
            service
                .resolve_variant("media-item", &image, 360)
                .await
                .is_none()
        );
        assert!(
            service
                .resolve_variant("media-item", &image, 360)
                .await
                .is_none()
        );
        assert_eq!(service.generation_count(), 0);
    }

    #[tokio::test]
    async fn evicts_the_oldest_file_when_the_file_limit_is_reached() {
        let temp = tempfile::tempdir().expect("temp dir");
        let first = temp.path().join("first.jpg");
        let second = temp.path().join("second.jpg");
        write_jpeg(&first, 800, 1200);
        write_jpeg(&second, 800, 1200);
        let mut limits = settings(true);
        limits.max_files = 100;
        let service = service(&temp.path().join("config"), limits.clone());
        let first_image = source(first, 800, 1200, "e".repeat(64));
        let second_image = source(second, 800, 1200, "f".repeat(64));
        let first_variant = service
            .resolve_variant("media-item", &first_image, 360)
            .await
            .expect("first variant");
        assert!(first_variant.path.exists());
        limits.max_files = 1;
        // Directly tighten the limit the same way an admin update would.
        service.apply_settings(limits);
        let second_variant = service
            .resolve_variant("media-item", &second_image, 360)
            .await
            .expect("second variant");
        service.wait_for_evictions().await;
        assert!(second_variant.path.exists());
        assert!(!first_variant.path.exists());
    }

    #[tokio::test]
    async fn startup_scan_removes_empty_and_temporary_files() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cache = temp.path().join("config");
        let shard = cache
            .join("image-cache")
            .join(CACHE_VERSION_DIRECTORY)
            .join(item_relative_directory("media-item").expect("item directory"));
        fs::create_dir_all(&shard).expect("shard");
        let tag = "a".repeat(64);
        let empty = shard.join(format!("{tag}-w360.jpg"));
        fs::write(&empty, b"").expect("empty");
        let temporary = shard.join(".lux-test.tmp");
        fs::write(&temporary, b"partial").expect("temporary");
        let service = service(&cache, settings(true));
        service.scan_cache().await.expect("scan");
        assert!(!empty.exists());
        assert!(!temporary.exists());
    }

    #[tokio::test]
    async fn disabled_switch_never_generates() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("poster.jpg");
        write_jpeg(&source_path, 800, 1200);
        let service = service(&temp.path().join("config"), settings(false));
        let image = source(source_path, 800, 1200, "1".repeat(64));
        assert!(
            service
                .resolve_variant("media-item", &image, 360)
                .await
                .is_none()
        );
        assert_eq!(service.generation_count(), 0);
    }

    #[tokio::test]
    async fn unsupported_image_types_keep_the_original() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("poster.jpg");
        write_jpeg(&source_path, 800, 1200);
        let service = service(&temp.path().join("config"), settings(true));
        for image_type in ["LOGO", "ART", "BANNER", "DISC", "WALLPAPER"] {
            let mut image = source(source_path.clone(), 800, 1200, "5".repeat(64));
            image.image_type = image_type.to_owned();
            assert!(
                service
                    .resolve_variant("media-item", &image, 360)
                    .await
                    .is_none(),
                "{image_type} must not generate variants"
            );
        }
        assert_eq!(service.generation_count(), 0);
    }

    #[tokio::test]
    async fn invalid_content_tags_never_touch_the_cache() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("poster.jpg");
        write_jpeg(&source_path, 800, 1200);
        let service = service(&temp.path().join("config"), settings(true));
        let mut image = source(source_path.clone(), 800, 1200, "g".repeat(64));
        image.content_tag = Some("../../etc/passwd".to_owned());
        assert!(
            service
                .resolve_variant("media-item", &image, 360)
                .await
                .is_none()
        );
        image.content_tag = Some("A".repeat(64));
        assert!(
            service
                .resolve_variant("media-item", &image, 360)
                .await
                .is_none()
        );
        assert_eq!(service.generation_count(), 0);
        assert!(!temp.path().join("config").join("image-cache").exists());
    }

    #[tokio::test]
    async fn applies_exif_orientation_before_resizing() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source_path = temp.path().join("rotated.jpg");
        write_jpeg_with_orientation(&source_path, 1200, 600, 6);
        let service = service(&temp.path().join("config"), settings(true));
        let image = source(source_path, 1200, 600, "2".repeat(64));
        let variant = service
            .resolve_variant("media-item", &image, 360)
            .await
            .expect("variant");
        let (width, height) = image::image_dimensions(&variant.path).expect("dimensions");
        assert_eq!(height, 360);
        assert!(width.abs_diff(180) <= 1);
    }

    #[tokio::test]
    async fn byte_limit_evicts_old_entries() {
        let temp = tempfile::tempdir().expect("temp dir");
        let first = temp.path().join("first.jpg");
        let second = temp.path().join("second.jpg");
        write_jpeg(&first, 1600, 1200);
        write_jpeg(&second, 1600, 1200);
        let service = service(&temp.path().join("config"), settings(true));
        let first_image = source(first, 1600, 1200, "3".repeat(64));
        let second_image = source(second, 1600, 1200, "4".repeat(64));
        let first_variant = service
            .resolve_variant("media-item", &first_image, 360)
            .await
            .expect("first variant");
        let mut limit = first_variant.content_length + 1024;
        let mut limits = settings(true);
        limits.max_bytes = limit;
        service.apply_settings(limits.clone());
        let second_variant = service
            .resolve_variant("media-item", &second_image, 360)
            .await
            .expect("second variant");
        service.wait_for_evictions().await;
        assert!(second_variant.content_length > 1024);
        assert!(!first_variant.path.exists());
        assert_eq!(service.stats().files, 1);
        // Leave headroom: the retained entry is the one that is still within
        // the configured budget for normal-sized variants.
        limit = second_variant.content_length;
        limits.max_bytes = limit;
        service.apply_settings(limits);
        assert!(service.stats().bytes >= second_variant.content_length);
    }

    #[test]
    fn header_dimensions_short_circuit_no_resize_before_pixel_decode() {
        let temp = tempfile::tempdir().expect("temp dir");
        let valid = temp.path().join("small.png");
        let image = RgbImage::from_pixel(300, 200, Rgb([20, 40, 80]));
        image
            .save_with_format(&valid, ImageFormat::Png)
            .expect("valid png");
        let full_bytes = fs::read(&valid).expect("png bytes");
        // Keep the PNG signature + IHDR chunk and truncate IDAT/IEND so full pixel decoding would
        // fail with `Decode` if `DynamicImage::from_decoder` ran.
        let truncated = temp.path().join("truncated-small.png");
        fs::write(&truncated, &full_bytes[..45.min(full_bytes.len())]).expect("truncated png");
        let target = temp.path().join("out.jpg");

        let err = generate_variant_blocking(&truncated, &target, 360)
            .expect_err("small image must not be upscaled");
        assert!(
            matches!(err, VariantGenerationError::NoResize),
            "expected NoResize before pixel decode, got {err:?}"
        );
    }

    #[test]
    fn lru_index_evicts_least_recently_hit_entries_in_order() {
        let mut lru = LruIndex::default();
        let key = |id: &str| VariantKey {
            item_directory: PathBuf::from(id),
            content_tag: "a".repeat(64),
            width: 360,
        };
        let k1 = key("item-1");
        let k2 = key("item-2");
        let k3 = key("item-3");
        lru.record_hit(&k1, 100);
        lru.record_hit(&k2, 200);
        lru.record_hit(&k3, 300);
        // Refresh k1 so k2 becomes the oldest entry, with updated byte size.
        lru.record_hit(&k1, 150);
        assert_eq!(lru.total_files, 3);
        assert_eq!(lru.total_bytes, 650);

        let mut budget = settings(true);
        budget.max_files = 1;
        let evicted = lru.eviction_candidates(&budget, &k1);
        assert_eq!(evicted, vec![k2, k3]);
        assert_eq!(lru.total_files, 1);
        assert_eq!(lru.total_bytes, 150);
    }

    #[tokio::test]
    async fn identical_images_are_isolated_by_media_item_and_width() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("poster.jpg");
        write_jpeg(&path, 1200, 800);
        let cache = service(&temp.path().join("config"), settings(true));
        let image = source(path, 1200, 800, "a".repeat(64));
        let first = cache
            .resolve_variant("first-item", &image, 360)
            .await
            .expect("first");
        let second = cache
            .resolve_variant("second-item", &image, 360)
            .await
            .expect("second");
        let wider = cache
            .resolve_variant("first-item", &image, 720)
            .await
            .expect("wider");
        assert_ne!(first.path, second.path);
        assert_ne!(first.path, wider.path);
        assert_eq!(
            fs::read(&first.path).expect("first bytes"),
            fs::read(&second.path).expect("second bytes")
        );
        assert_eq!(cache.stats().files, 3);
        let mut limits = settings(true);
        limits.max_files = 1;
        cache.apply_settings(limits);
        cache
            .resolve_variant("first-item", &image, 360)
            .await
            .expect("hit");
        cache.wait_for_evictions().await;
        assert!(first.path.exists());
        assert!(!second.path.exists());
        assert!(!wider.path.exists());
    }

    #[tokio::test]
    async fn invalid_item_ids_never_touch_the_cache() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("poster.jpg");
        write_jpeg(&path, 1200, 800);
        let cache = service(&temp.path().join("config"), settings(true));
        let image = source(path, 1200, 800, "a".repeat(64));
        for item_id in ["", "..", "../escape", "/absolute", "a/b", "a\\b"] {
            assert!(cache.resolve_variant(item_id, &image, 360).await.is_none());
        }
        assert!(!cache.cache_root.exists());
    }

    #[tokio::test]
    async fn startup_scan_restores_item_entries_and_removes_only_recognized_legacy_files() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = temp.path().join("config");
        let cache = service(&config, settings(true));
        let item = cache
            .cache_root
            .join(item_relative_directory("media-item").expect("item"));
        fs::create_dir_all(&item).expect("item directory");
        let tag = "a".repeat(64);
        let name = format!("{tag}-w360.jpg");
        let current = item.join(&name);
        fs::write(&current, b"cached jpeg").expect("current");
        let legacy_dir = cache.cache_root.join("aa");
        fs::create_dir_all(&legacy_dir).expect("legacy directory");
        let legacy = legacy_dir.join(&name);
        let unrelated = legacy_dir.join("notes.txt");
        fs::write(&legacy, b"old cache").expect("legacy");
        fs::write(&unrelated, b"unrelated").expect("unrelated");
        let misplaced = legacy_dir.join("media-item");
        fs::create_dir_all(&misplaced).expect("misplaced item");
        fs::write(misplaced.join(&name), b"not indexed").expect("misplaced");
        cache.scan_cache().await.expect("scan");
        assert_eq!(cache.stats().files, 1);
        assert_eq!(cache.stats().bytes, 11);
        assert!(current.exists());
        assert!(!legacy.exists());
        assert!(unrelated.exists());
        let mut limits = settings(true);
        limits.max_files = 0;
        cache.apply_settings(limits);
        cache.scan_cache().await.expect("scan with budget");
        assert!(!current.exists());
        assert_eq!(cache.stats().files, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_scan_does_not_follow_item_or_file_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().expect("temp dir");
        let cache = service(&temp.path().join("config"), settings(true));
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        let name = format!("{}-w360.jpg", "a".repeat(64));
        fs::write(outside.join(&name), b"outside").expect("outside cache");
        let item = cache
            .cache_root
            .join(item_relative_directory("media-item").expect("item"));
        fs::create_dir_all(item.parent().expect("shard")).expect("shard");
        symlink(&outside, &item).expect("item symlink");
        cache.scan_cache().await.expect("scan");
        assert_eq!(cache.stats().files, 0);
        fs::remove_file(&item).expect("remove symlink");
        fs::create_dir_all(&item).expect("item directory");
        symlink(outside.join(&name), item.join(&name)).expect("file symlink");
        cache.scan_cache().await.expect("scan");
        assert_eq!(cache.stats().files, 0);
        assert!(outside.join(name).exists());
    }

    fn write_jpeg_with_orientation(path: &Path, width: u32, height: u32, orientation: u16) {
        let image = RgbImage::from_pixel(width, height, Rgb([30, 60, 90]));
        let mut encoded = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut encoded), ImageFormat::Jpeg)
            .expect("jpeg encode");
        let exif = exif_segment(orientation);
        let mut with_exif = Vec::with_capacity(encoded.len() + exif.len());
        with_exif.extend_from_slice(&encoded[..2]);
        with_exif.extend_from_slice(&exif);
        with_exif.extend_from_slice(&encoded[2..]);
        fs::write(path, with_exif).expect("write oriented jpeg");
    }

    fn exif_segment(orientation: u16) -> Vec<u8> {
        // Minimal little-endian TIFF header with one Orientation tag.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0u32.to_le_bytes());
        let mut payload = Vec::new();
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&tiff);
        let mut segment = Vec::new();
        segment.extend_from_slice(&[0xFF, 0xE1]);
        segment.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        segment.extend_from_slice(&payload);
        segment
    }

    #[test]
    fn deterministic_variant_etag_validates_eligibility_without_disk_access() {
        let temp = tempfile::tempdir().expect("temp dir");
        let missing_path = temp.path().join("does-not-exist.jpg");
        let service = service(&temp.path().join("config"), settings(true));
        let tag = "a".repeat(64);
        let mut image = source(missing_path, 1600, 2400, tag.clone());
        image.content_length = 123_456;

        assert_eq!(
            service.deterministic_variant_etag("media-item", &image, 360),
            Some(format!("\"{tag}-w360\""))
        );
        // Invalid item ID, unsupported type, small source, or disabled switch return None.
        assert_eq!(
            service.deterministic_variant_etag("../escape", &image, 360),
            None
        );
        image.width = Some(300);
        image.height = Some(200);
        assert_eq!(
            service.deterministic_variant_etag("media-item", &image, 360),
            None
        );
        image.width = Some(1600);
        image.height = Some(2400);
        image.image_type = "LOGO".to_owned();
        assert_eq!(
            service.deterministic_variant_etag("media-item", &image, 360),
            None
        );
        image.image_type = "POSTER".to_owned();
        service.apply_settings(settings(false));
        assert_eq!(
            service.deterministic_variant_etag("media-item", &image, 360),
            None
        );
        assert!(!temp.path().join("config").join("image-cache").exists());
    }

    #[test]
    fn direct_rgb8_resize_selects_triangle_above_two_x_and_preserves_aspect() {
        assert_eq!(resize_filter_for_downscale(1600, 360), FilterType::Triangle);
        assert_eq!(
            resize_filter_for_downscale(1600, 1280),
            FilterType::CatmullRom
        );
        let rgb = RgbImage::from_pixel(1536, 1024, Rgb([12, 34, 56]));
        let resized = resize_to_rgb8(DynamicImage::ImageRgb8(rgb), 360);
        assert_eq!(resized.dimensions(), (360, 240));
        assert_eq!(*resized.get_pixel(10, 10), Rgb([12, 34, 56]));
    }

    #[test]
    fn lru_coalesces_hot_repeat_hits_without_advancing_clock() {
        let mut lru = LruIndex::default();
        let now = Instant::now();
        let make_key = |i: usize| VariantKey {
            item_directory: PathBuf::from(format!("item-{i}")),
            content_tag: "a".repeat(64),
            width: 360,
        };
        for i in 0..20 {
            lru.record_hit_at(&make_key(i), 100, now);
        }
        let clock_before = lru.clock;
        // Hitting the newest entry (19) and a warm top-quartile entry (17) within 30s coalesces.
        lru.record_hit_at(&make_key(19), 100, now + Duration::from_secs(5));
        lru.record_hit_at(&make_key(17), 100, now + Duration::from_secs(5));
        assert_eq!(lru.clock, clock_before);
        // After the coalesce interval, hitting a warm entry updates the clock.
        lru.record_hit_at(
            &make_key(17),
            100,
            now + LRU_HIT_COALESCE_INTERVAL + Duration::from_secs(1),
        );
        assert_eq!(lru.clock, clock_before + 1);
    }
}
