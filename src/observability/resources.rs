use std::{
    collections::{BTreeMap, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{fs, sync::Mutex as AsyncMutex};

mod cpu_capacity;

pub(crate) async fn probe_cpu_capacity() -> cpu_capacity::CpuCapacity {
    cpu_capacity::current_cpu_capacity().await
}

pub(crate) async fn automatic_probe_concurrency() -> usize {
    cpu_capacity::automatic_probe_concurrency().await
}

/// Returns `(worker_threads, max_blocking_threads)` for the process Tokio runtime, bounded by
/// container cgroup CPU quota/cpuset and capped at 128 blocking threads unless overridden via
/// `LUX_TOKIO_WORKER_THREADS` / `LUX_TOKIO_MAX_BLOCKING_THREADS`.
pub fn tokio_runtime_thread_budget() -> (usize, usize) {
    let capacity = cpu_capacity::discover_cpu_capacity_sync();
    let worker_override = std::env::var("LUX_TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok());
    let blocking_override = std::env::var("LUX_TOKIO_MAX_BLOCKING_THREADS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok());
    cpu_capacity::runtime_thread_budget_for_cores(
        capacity.effective_cores,
        worker_override,
        blocking_override,
    )
}

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MEDIA_PATH: &str = "/media";
const HOME_LATENCY_SAMPLE_CAPACITY: usize = 64;
const HOME_P95_DEGRADED_MS: u64 = 300;
const HOME_P95_TARGET_MS: u64 = 400;
const PROBE_HOME_LATENCY_WINDOW: Duration = Duration::from_secs(30);
const PROBE_MEMORY_SAMPLE_TTL: Duration = Duration::from_secs(5);
const PROBE_PRESSURE_MAX_AGE: Duration = Duration::from_secs(10);
const RESOURCE_SNAPSHOT_CACHE_TTL: Duration = Duration::from_secs(2);
const MEDIA_STORAGE_CACHE_TTL: Duration = Duration::from_secs(30);
const METADATA_METRIC_SAMPLE_CAPACITY: usize = 128;
const METADATA_GLOBAL_HARD_CAP: usize = 16;
const METADATA_P95_SEVERE_MS: u64 = 1_000;
const METADATA_QUEUE_CLAIM_DEGRADED_MS: u64 = 250;
const METADATA_QUEUE_CLAIM_SEVERE_MS: u64 = 1_000;

#[derive(Clone, Copy)]
struct HomeLatencySample {
    recorded_at: Instant,
    duration_ms: u64,
}

#[derive(Clone, Copy)]
struct CachedProbeMemory {
    sampled_at: Instant,
    usage_percent: Option<f64>,
}

impl CachedProbeMemory {
    fn is_fresh_at(self, now: Instant) -> bool {
        now.saturating_duration_since(self.sampled_at) < PROBE_MEMORY_SAMPLE_TTL
    }
}

#[derive(Clone)]
struct CachedSystemResources {
    sampled_at: Instant,
    cpu: CpuSnapshot,
    memory: MemorySnapshot,
}

impl CachedSystemResources {
    fn is_fresh_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.sampled_at) < RESOURCE_SNAPSHOT_CACHE_TTL
    }
}

#[derive(Clone)]
struct CachedMediaStorage {
    sampled_at: Instant,
    path: PathBuf,
    snapshot: MediaStorageSnapshot,
}

impl CachedMediaStorage {
    fn is_fresh_for(&self, path: &Path, now: Instant) -> bool {
        self.path == path
            && now.saturating_duration_since(self.sampled_at) < MEDIA_STORAGE_CACHE_TTL
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProbePressure {
    pub(crate) home_p95_ms: Option<u64>,
    pub(crate) container_memory_usage_percent: Option<f64>,
    pub(crate) sampled_at: Instant,
}

impl ProbePressure {
    pub(crate) fn is_fresh_at(self, now: Instant) -> bool {
        now.saturating_duration_since(self.sampled_at) < PROBE_PRESSURE_MAX_AGE
    }
}

fn percentile95_values(values: impl Iterator<Item = u64>) -> Option<u64> {
    let mut sorted = values.collect::<Vec<_>>();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_unstable();
    let index = (sorted.len() * 95).div_ceil(100).saturating_sub(1);
    sorted.get(index).copied()
}

#[derive(Clone)]
pub struct ResourceMetrics {
    started_at: Instant,
    cpu_sample: Arc<Mutex<Option<CpuSample>>>,
    home_latency_samples: Arc<Mutex<VecDeque<HomeLatencySample>>>,
    probe_memory: Arc<AsyncMutex<Option<CachedProbeMemory>>>,
    system_resources: Arc<AsyncMutex<Option<CachedSystemResources>>>,
    media_storage: Arc<AsyncMutex<Option<CachedMediaStorage>>>,
    metadata: Arc<Mutex<MetadataMetricState>>,
}

impl Default for ResourceMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            cpu_sample: Arc::new(Mutex::new(None)),
            home_latency_samples: Arc::new(Mutex::new(VecDeque::with_capacity(
                HOME_LATENCY_SAMPLE_CAPACITY,
            ))),
            probe_memory: Arc::new(AsyncMutex::new(None)),
            system_resources: Arc::new(AsyncMutex::new(None)),
            media_storage: Arc::new(AsyncMutex::new(None)),
            metadata: Arc::new(Mutex::new(MetadataMetricState::default())),
        }
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Returns a lock-free/non-blocking snapshot of `(cpu_percent, memory_used_mb,
    /// memory_total_mb, uptime_secs)` for embedded telemetry consumers (such as Hexgate's
    /// dashboard sampler) without blocking Tokio workers. Triggers a background refresh when
    /// the cached system snapshot is missing or stale.
    pub fn try_cached_host_telemetry(&self) -> (f64, u64, u64, u64) {
        let uptime_secs = self.started_at.elapsed().as_secs();
        let now = Instant::now();
        let mut needs_refresh = true;
        let mut cpu_percent = 0.0;
        let mut memory_used_mb = 0;
        let mut memory_total_mb = 0;

        if let Ok(guard) = self.system_resources.try_lock()
            && let Some(cached) = guard.as_ref()
        {
            needs_refresh = !cached.is_fresh_at(now);
            cpu_percent = cached.cpu.usage_percent.unwrap_or(0.0).clamp(0.0, 100.0);
            memory_used_mb = cached.memory.used_bytes.unwrap_or(0) / (1024 * 1024);
            memory_total_mb = cached
                .memory
                .limit_bytes
                .or(cached.memory.host_total_bytes)
                .unwrap_or(0)
                / (1024 * 1024);
        }

        if needs_refresh && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let metrics = self.clone();
            handle.spawn(async move {
                let _ = metrics.snapshot().await;
            });
        }

        (cpu_percent, memory_used_mb, memory_total_mb, uptime_secs)
    }

    pub fn record_home_latency(&self, duration: Duration) {
        let Ok(mut samples) = self.home_latency_samples.lock() else {
            return;
        };
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        if samples.len() >= HOME_LATENCY_SAMPLE_CAPACITY {
            samples.pop_front();
        }
        samples.push_back(HomeLatencySample {
            recorded_at: Instant::now(),
            duration_ms,
        });
    }

    pub fn home_latency_p95_ms(&self) -> Option<u64> {
        let Ok(samples) = self.home_latency_samples.lock() else {
            return None;
        };
        percentile95_values(samples.iter().map(|sample| sample.duration_ms))
    }

    pub(crate) async fn probe_pressure(&self) -> ProbePressure {
        let now = Instant::now();
        let home_p95_ms = self.home_latency_p95_since(now, PROBE_HOME_LATENCY_WINDOW);
        let memory = {
            let mut cached = self.probe_memory.lock().await;
            let now = Instant::now();
            if let Some(sample) = *cached
                && sample.is_fresh_at(now)
            {
                sample
            } else {
                let usage_percent = memory_snapshot().await.usage_percent;
                let sample = CachedProbeMemory {
                    sampled_at: Instant::now(),
                    usage_percent,
                };
                *cached = Some(sample);
                sample
            }
        };
        ProbePressure {
            home_p95_ms,
            container_memory_usage_percent: memory.usage_percent,
            sampled_at: Instant::now(),
        }
    }

    fn home_latency_p95_since(&self, now: Instant, window: Duration) -> Option<u64> {
        let samples = self.home_latency_samples.lock().ok()?;
        percentile95_values(samples.iter().filter_map(|sample| {
            (now.saturating_duration_since(sample.recorded_at) < window)
                .then_some(sample.duration_ms)
        }))
    }

    pub fn record_metadata_stage(&self, stage: &str, duration: Duration) {
        let Some(stage) = metadata_stage_name(stage) else {
            return;
        };
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        increment_counter(&mut metrics.counters, &format!("stage.{stage}.count"), 1);
        let samples = metrics
            .durations_ms
            .entry(stage.to_owned())
            .or_insert_with(|| VecDeque::with_capacity(METADATA_METRIC_SAMPLE_CAPACITY));
        if samples.len() == METADATA_METRIC_SAMPLE_CAPACITY {
            samples.pop_front();
        }
        samples.push_back(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
    }

    pub fn record_metadata_batch(
        &self,
        stage: &str,
        item_count: usize,
        duration: Duration,
        complete: bool,
    ) {
        let Some(stage) = metadata_batch_name(stage) else {
            return;
        };
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        let item_count = u64::try_from(item_count).unwrap_or(u64::MAX);
        increment_counter(&mut metrics.counters, &format!("batch.{stage}.count"), 1);
        increment_counter(
            &mut metrics.counters,
            &format!("batch.{stage}.items"),
            item_count,
        );
        let max_items = metrics
            .counters
            .entry(format!("batch.{stage}.max_items"))
            .or_default();
        *max_items = (*max_items).max(item_count);
        let outcome = if complete { "success" } else { "error" };
        increment_counter(
            &mut metrics.counters,
            &format!("batch.{stage}.{outcome}.count"),
            1,
        );
        drop(metrics);
        self.record_metadata_stage(stage, duration);
    }

    pub fn record_local_nfo_actor_credit_transaction(
        &self,
        item_replacement_count: usize,
        credit_entry_count: usize,
        duration: Duration,
        success: bool,
    ) {
        const STAGE: &str = "local_nfo_actor_credits_tx";
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        let item_count = u64::try_from(item_replacement_count).unwrap_or(u64::MAX);
        let credit_count = u64::try_from(credit_entry_count).unwrap_or(u64::MAX);
        increment_counter(
            &mut metrics.counters,
            "batch.local_nfo_actor_credits_tx.count",
            1,
        );
        increment_counter(
            &mut metrics.counters,
            "batch.local_nfo_actor_credits_tx.items",
            item_count,
        );
        increment_counter(
            &mut metrics.counters,
            "batch.local_nfo_actor_credits_tx.credit_entries",
            credit_count,
        );
        let max_items = metrics
            .counters
            .entry("batch.local_nfo_actor_credits_tx.max_items".to_owned())
            .or_default();
        *max_items = (*max_items).max(item_count);
        increment_counter(
            &mut metrics.counters,
            if success {
                "batch.local_nfo_actor_credits_tx.success.count"
            } else {
                "batch.local_nfo_actor_credits_tx.error.count"
            },
            1,
        );
        let samples = metrics
            .durations_ms
            .entry(STAGE.to_owned())
            .or_insert_with(|| VecDeque::with_capacity(METADATA_METRIC_SAMPLE_CAPACITY));
        if samples.len() == METADATA_METRIC_SAMPLE_CAPACITY {
            samples.pop_front();
        }
        samples.push_back(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
    }

    pub fn record_local_nfo_state_transaction(
        &self,
        metadata_update_count: usize,
        default_repair_count: usize,
        duration: Duration,
        success: bool,
    ) {
        const STAGE: &str = "local_nfo_state_tx";
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        let metadata_update_count = u64::try_from(metadata_update_count).unwrap_or(u64::MAX);
        let default_repair_count = u64::try_from(default_repair_count).unwrap_or(u64::MAX);
        let item_count = metadata_update_count.saturating_add(default_repair_count);
        increment_counter(&mut metrics.counters, "batch.local_nfo_state_tx.count", 1);
        increment_counter(
            &mut metrics.counters,
            "batch.local_nfo_state_tx.items",
            item_count,
        );
        increment_counter(
            &mut metrics.counters,
            "batch.local_nfo_state_tx.metadata_updates",
            metadata_update_count,
        );
        increment_counter(
            &mut metrics.counters,
            "batch.local_nfo_state_tx.default_repairs",
            default_repair_count,
        );
        let max_items = metrics
            .counters
            .entry("batch.local_nfo_state_tx.max_items".to_owned())
            .or_default();
        *max_items = (*max_items).max(item_count);
        increment_counter(
            &mut metrics.counters,
            if success {
                "batch.local_nfo_state_tx.success.count"
            } else {
                "batch.local_nfo_state_tx.error.count"
            },
            1,
        );
        let samples = metrics
            .durations_ms
            .entry(STAGE.to_owned())
            .or_insert_with(|| VecDeque::with_capacity(METADATA_METRIC_SAMPLE_CAPACITY));
        if samples.len() == METADATA_METRIC_SAMPLE_CAPACITY {
            samples.pop_front();
        }
        samples.push_back(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
    }

    pub fn record_metadata_request(&self, capability: &str, cache_hit: bool) {
        let Some(capability) = metadata_capability_name(capability) else {
            return;
        };
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        increment_counter(
            &mut metrics.counters,
            &format!("request.{capability}.count"),
            1,
        );
        increment_counter(
            &mut metrics.counters,
            if cache_hit {
                "cache.hit.count"
            } else {
                "cache.miss.count"
            },
            1,
        );
    }

    pub fn record_metadata_retry(&self, capability: &str) {
        let Some(capability) = metadata_capability_name(capability) else {
            return;
        };
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        increment_counter(
            &mut metrics.counters,
            &format!("retry.{capability}.count"),
            1,
        );
    }

    pub fn record_metadata_image_retry(&self) {
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        increment_counter(&mut metrics.counters, "retry.image_download.count", 1);
    }

    pub fn record_metadata_image_bytes(&self, bytes: u64) {
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        let current = metrics
            .counters
            .entry("image.bytes".to_owned())
            .or_default();
        *current = current.saturating_add(bytes);
    }

    pub fn record_metadata_cache_persist(&self, duration: Duration, success: bool) {
        self.record_metadata_stage("cache_persist", duration);
        let Ok(mut metrics) = self.metadata.lock() else {
            return;
        };
        let counter = if success {
            "cache.persist.success.count"
        } else {
            "cache.persist.error.count"
        };
        increment_counter(&mut metrics.counters, counter, 1);
    }

    pub async fn cpu_limit_cores(&self) -> Option<f64> {
        read_cpu_usage().await.and_then(|(_, limit)| limit)
    }

    pub async fn background_concurrency(&self, configured: usize) -> usize {
        let available_parallelism = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(1);
        let (cpu_limit, memory) = tokio::join!(self.cpu_limit_cores(), memory_snapshot());
        recommended_background_concurrency(
            configured,
            available_parallelism,
            self.home_latency_p95_ms(),
            cpu_limit,
            memory.usage_percent,
        )
    }

    pub async fn metadata_concurrency(&self, configured: usize) -> usize {
        let (cpu, memory) = self.cached_system_resources().await;
        recommended_metadata_concurrency(
            configured,
            self.home_latency_p95_ms(),
            memory.usage_percent,
            cpu.usage_percent,
            self.metadata_stage_p95_ms("queue_claim"),
            METADATA_GLOBAL_HARD_CAP,
        )
    }

    pub async fn image_concurrency(&self, configured: usize) -> usize {
        self.metadata_concurrency(configured).await
    }

    fn metadata_stage_p95_ms(&self, stage: &str) -> Option<u64> {
        let metrics = self.metadata.lock().ok()?;
        percentile95(metrics.durations_ms.get(stage)?)
    }

    pub async fn snapshot(&self) -> ResourceSnapshot {
        let ((cpu, memory), media_storage) = tokio::join!(
            self.cached_system_resources(),
            self.cached_media_storage(MEDIA_PATH),
        );
        let metadata = self.metadata_snapshot();
        ResourceSnapshot {
            runtime_seconds: self.started_at.elapsed().as_secs(),
            cpu,
            memory,
            media_storage,
            metadata,
        }
    }

    #[cfg(test)]
    async fn snapshot_uncached(&self) -> ResourceSnapshot {
        let (cpu, memory, media_storage) = tokio::join!(
            cpu_snapshot(Arc::clone(&self.cpu_sample)),
            memory_snapshot(),
            media_storage_snapshot_for_path(MEDIA_PATH),
        );
        let metadata = self.metadata_snapshot();
        ResourceSnapshot {
            runtime_seconds: self.started_at.elapsed().as_secs(),
            cpu,
            memory,
            media_storage,
            metadata,
        }
    }

    async fn cached_system_resources(&self) -> (CpuSnapshot, MemorySnapshot) {
        let mut cached = self.system_resources.lock().await;
        let now = Instant::now();
        if let Some(sample) = cached.as_ref()
            && sample.is_fresh_at(now)
        {
            return (sample.cpu.clone(), sample.memory.clone());
        }
        let (cpu, memory) = tokio::join!(
            cpu_snapshot(Arc::clone(&self.cpu_sample)),
            memory_snapshot(),
        );
        *cached = Some(CachedSystemResources {
            sampled_at: Instant::now(),
            cpu: cpu.clone(),
            memory: memory.clone(),
        });
        (cpu, memory)
    }

    async fn cached_media_storage(&self, path: &'static str) -> MediaStorageSnapshot {
        let mut cached = self.media_storage.lock().await;
        let now = Instant::now();
        if let Some(sample) = cached.as_ref()
            && sample.is_fresh_for(Path::new(path), now)
        {
            return sample.snapshot.clone();
        }
        let snapshot = media_storage_snapshot_for_path(path).await;
        *cached = Some(CachedMediaStorage {
            sampled_at: Instant::now(),
            path: PathBuf::from(path),
            snapshot: snapshot.clone(),
        });
        snapshot
    }

    fn metadata_snapshot(&self) -> MetadataPerformanceSnapshot {
        let Ok(metrics) = self.metadata.lock() else {
            return MetadataPerformanceSnapshot::default();
        };
        let stage_p95_ms = metrics
            .durations_ms
            .iter()
            .filter_map(|(stage, samples)| {
                percentile95(samples).map(|value| (stage.clone(), value))
            })
            .collect();
        MetadataPerformanceSnapshot {
            counters: metrics.counters.clone(),
            stage_p95_ms,
        }
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
pub struct ResourceSnapshot {
    pub runtime_seconds: u64,
    pub cpu: CpuSnapshot,
    pub memory: MemorySnapshot,
    #[serde(rename = "mediaStorage")]
    pub media_storage: MediaStorageSnapshot,
    pub metadata: MetadataPerformanceSnapshot,
}

#[derive(Debug, Default, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
pub struct MetadataPerformanceSnapshot {
    pub counters: BTreeMap<String, u64>,
    #[serde(rename = "stageP95Ms")]
    pub stage_p95_ms: BTreeMap<String, u64>,
}

#[derive(Default)]
struct MetadataMetricState {
    counters: BTreeMap<String, u64>,
    durations_ms: BTreeMap<String, VecDeque<u64>>,
}

fn increment_counter(counters: &mut BTreeMap<String, u64>, key: &str, amount: u64) {
    let value = counters.entry(key.to_owned()).or_default();
    *value = value.saturating_add(amount);
}

fn metadata_capability_name(value: &str) -> Option<&'static str> {
    Some(match value {
        "metadata.search" => "search",
        "metadata.get" => "get",
        "metadata.bundle" => "bundle",
        "metadata.images" => "images",
        "metadata.credits" => "credits",
        "metadata.externalIds" => "external_ids",
        "metadata.trailers" => "trailers",
        _ => return None,
    })
}

fn metadata_batch_name(value: &str) -> Option<&'static str> {
    Some(match value {
        "local_nfo_page" => "local_nfo_page",
        _ => return None,
    })
}

fn metadata_stage_name(value: &str) -> Option<&'static str> {
    match value {
        "local_nfo_page" => Some("local_nfo_page"),
        "local_nfo_state_tx" => Some("local_nfo_state_tx"),
        "queue_wait" => Some("queue_wait"),
        "queue_claim" => Some("queue_claim"),
        "item_total" => Some("item_total"),
        "image_download" => Some("image_download"),
        "image_download_queue" => Some("image_download_queue"),
        "image_write" => Some("image_write"),
        "image_write_queue" => Some("image_write_queue"),
        "cache_persist" => Some("cache_persist"),
        "nfo_write" => Some("nfo_write"),
        _ => metadata_capability_name(value),
    }
}

fn percentile95(samples: &VecDeque<u64>) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.iter().copied().collect::<Vec<_>>();
    sorted.sort_unstable();
    sorted
        .get((sorted.len() * 95).div_ceil(100).saturating_sub(1))
        .copied()
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
pub struct CpuSnapshot {
    pub available: bool,
    pub source: &'static str,
    #[serde(rename = "usageCores")]
    pub usage_cores: Option<f64>,
    #[serde(rename = "capacityCores")]
    pub capacity_cores: Option<f64>,
    #[serde(rename = "usagePercent")]
    pub usage_percent: Option<f64>,
    #[serde(rename = "limitCores")]
    pub limit_cores: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
pub struct MemorySnapshot {
    pub available: bool,
    pub source: &'static str,
    #[serde(rename = "usedBytes")]
    pub used_bytes: Option<u64>,
    #[serde(rename = "limitBytes")]
    pub limit_bytes: Option<u64>,
    /// Physical memory of the host (`/proc/meminfo`), shown as the capacity when no cgroup limit is set.
    #[serde(rename = "hostTotalBytes")]
    pub host_total_bytes: Option<u64>,
    #[serde(rename = "usagePercent")]
    pub usage_percent: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
pub struct MediaStorageSnapshot {
    pub available: bool,
    pub source: &'static str,
    pub path: &'static str,
    #[serde(rename = "totalBytes")]
    pub total_bytes: Option<u64>,
    #[serde(rename = "usedBytes")]
    pub used_bytes: Option<u64>,
    #[serde(rename = "availableBytes")]
    pub available_bytes: Option<u64>,
    #[serde(rename = "usagePercent")]
    pub usage_percent: Option<f64>,
}

#[derive(Clone, Copy)]
struct CpuSample {
    usage_usec: u64,
    observed_at: Instant,
}

async fn cpu_snapshot(previous_sample: Arc<Mutex<Option<CpuSample>>>) -> CpuSnapshot {
    let Some((usage_usec, limit_cores)) = read_cpu_usage().await else {
        return CpuSnapshot {
            available: false,
            source: "cgroup",
            usage_cores: None,
            capacity_cores: None,
            usage_percent: None,
            limit_cores: None,
        };
    };

    let capacity_cores = select_cpu_capacity(
        limit_cores,
        std::thread::available_parallelism()
            .ok()
            .map(|value| value.get()),
    );
    let observed_at = Instant::now();
    let previous = previous_sample.lock().ok().and_then(|mut sample| {
        sample.replace(CpuSample {
            usage_usec,
            observed_at,
        })
    });
    let usage_cores = previous.and_then(|sample| {
        let elapsed_usec = observed_at.checked_duration_since(sample.observed_at)?;
        let elapsed_usec = u64::try_from(elapsed_usec.as_micros()).ok()?;
        calculate_cpu_usage_cores(usage_usec.saturating_sub(sample.usage_usec), elapsed_usec)
    });
    let usage_percent = previous.and_then(|sample| {
        let elapsed_usec = observed_at.checked_duration_since(sample.observed_at)?;
        let elapsed_usec = u64::try_from(elapsed_usec.as_micros()).ok()?;
        let capacity = capacity_cores.filter(|capacity| *capacity > 0.0)?;
        calculate_cpu_usage_percent(
            usage_usec.saturating_sub(sample.usage_usec),
            elapsed_usec,
            capacity,
        )
        .map(|percent| percent.min(100.0))
    });

    CpuSnapshot {
        available: true,
        source: "cgroup",
        usage_cores,
        capacity_cores,
        usage_percent,
        limit_cores,
    }
}

#[derive(Default)]
struct CgroupPaths {
    v2_cpu_dir: Option<PathBuf>,
    v2_memory_dir: Option<PathBuf>,
    v1_cpuacct_dir: Option<PathBuf>,
    v1_cpu_dir: Option<PathBuf>,
    v1_memory_dir: Option<PathBuf>,
}

static CGROUP_PATHS: OnceLock<CgroupPaths> = OnceLock::new();
static HOST_MEMORY_TOTAL_BYTES: OnceLock<Option<u64>> = OnceLock::new();

async fn resolve_cgroup_paths() -> &'static CgroupPaths {
    if let Some(paths) = CGROUP_PATHS.get() {
        return paths;
    }
    let discovered = discover_cgroup_paths().await;
    let _ = CGROUP_PATHS.set(discovered);
    CGROUP_PATHS.get_or_init(CgroupPaths::default)
}

async fn discover_cgroup_paths() -> CgroupPaths {
    let Some(relative) = cgroup_relative_path().await else {
        return CgroupPaths::default();
    };
    let pid = std::process::id();
    let v2_candidates = cgroup_dir_candidates(PathBuf::from(CGROUP_ROOT), &relative);
    let (v2_cpu_dir, v2_memory_dir) = tokio::join!(
        find_verified_cgroup_dir(v2_candidates.clone(), pid, "cpu.stat"),
        find_verified_cgroup_dir(v2_candidates, pid, "memory.current"),
    );

    let (v1_cpuacct_dir, v1_cpu_dir) = if v2_cpu_dir.is_none() {
        let cpu_cpuacct_for_acct =
            cgroup_dir_candidates(Path::new(CGROUP_ROOT).join("cpu,cpuacct"), &relative);
        let cpu_cpuacct_for_cpu = cpu_cpuacct_for_acct.clone();
        let cpuacct_only = cgroup_dir_candidates(Path::new(CGROUP_ROOT).join("cpuacct"), &relative);
        let cpu_only = cgroup_dir_candidates(Path::new(CGROUP_ROOT).join("cpu"), &relative);
        let (cpuacct_dir, cpu_dir) = tokio::join!(
            async {
                if let Some(dir) =
                    find_verified_cgroup_dir(cpu_cpuacct_for_acct, pid, "cpuacct.usage").await
                {
                    return Some(dir);
                }
                find_verified_cgroup_dir(cpuacct_only, pid, "cpuacct.usage").await
            },
            async {
                if let Some(dir) =
                    find_verified_cgroup_dir(cpu_cpuacct_for_cpu, pid, "cpu.cfs_quota_us").await
                {
                    return Some(dir);
                }
                find_verified_cgroup_dir(cpu_only, pid, "cpu.cfs_quota_us").await
            },
        );
        (cpuacct_dir, cpu_dir)
    } else {
        (None, None)
    };

    let v1_memory_dir = if v2_memory_dir.is_none() {
        let memory = cgroup_dir_candidates(Path::new(CGROUP_ROOT).join("memory"), &relative);
        find_verified_cgroup_dir(memory, pid, "memory.usage_in_bytes").await
    } else {
        None
    };

    CgroupPaths {
        v2_cpu_dir,
        v2_memory_dir,
        v1_cpuacct_dir,
        v1_cpu_dir,
        v1_memory_dir,
    }
}

fn cgroup_dir_candidates(base: PathBuf, relative: &Path) -> Vec<PathBuf> {
    if relative.as_os_str().is_empty() {
        vec![base]
    } else {
        vec![base.join(relative), base]
    }
}

async fn find_verified_cgroup_dir(
    candidates: Vec<PathBuf>,
    pid: u32,
    probe_file: &str,
) -> Option<PathBuf> {
    for dir in candidates {
        let Ok(processes) = fs::read_to_string(dir.join("cgroup.procs")).await else {
            continue;
        };
        if !process_is_member(&processes, pid) {
            continue;
        }
        if fs::read_to_string(dir.join(probe_file)).await.is_ok() {
            return Some(dir);
        }
    }
    None
}

async fn host_memory_total_bytes() -> Option<u64> {
    if let Some(&cached) = HOST_MEMORY_TOTAL_BYTES.get() {
        return cached;
    }
    let total = fs::read_to_string("/proc/meminfo")
        .await
        .ok()
        .and_then(|meminfo| parse_meminfo_total_bytes(&meminfo));
    let _ = HOST_MEMORY_TOTAL_BYTES.set(total);
    HOST_MEMORY_TOTAL_BYTES.get().copied().flatten()
}

async fn read_cpu_usage() -> Option<(u64, Option<f64>)> {
    let paths = resolve_cgroup_paths().await;
    if let Some(dir) = paths.v2_cpu_dir.as_deref() {
        let (stat, max) = tokio::join!(
            fs::read_to_string(dir.join("cpu.stat")),
            fs::read_to_string(dir.join("cpu.max")),
        );
        let usage_usec = parse_keyed_value(&stat.ok()?, "usage_usec")?;
        let max = max.ok()?;
        return Some((usage_usec, parse_cpu_limit(&max)));
    }

    let cpuacct_dir = paths.v1_cpuacct_dir.as_deref()?;
    let usage_ns = fs::read_to_string(cpuacct_dir.join("cpuacct.usage"))
        .await
        .ok()
        .and_then(|value| parse_unsigned(&value))?;
    let limit_cores = if let Some(cpu_dir) = paths.v1_cpu_dir.as_deref() {
        let (quota, period) = tokio::join!(
            fs::read_to_string(cpu_dir.join("cpu.cfs_quota_us")),
            fs::read_to_string(cpu_dir.join("cpu.cfs_period_us")),
        );
        quota
            .ok()
            .zip(period.ok())
            .and_then(|(quota, period)| parse_cpu_quota(&quota, &period))
    } else {
        None
    };
    Some((usage_ns / 1_000, limit_cores))
}

async fn memory_snapshot() -> MemorySnapshot {
    let paths = resolve_cgroup_paths().await;
    let ((current, limit), host_total) = tokio::join!(
        async {
            if let Some(dir) = paths.v2_memory_dir.as_deref() {
                let (current, limit) = tokio::join!(
                    fs::read_to_string(dir.join("memory.current")),
                    fs::read_to_string(dir.join("memory.max")),
                );
                (
                    current.ok().and_then(|value| parse_unsigned(&value)),
                    limit.ok().and_then(|value| parse_cgroup_limit(&value)),
                )
            } else if let Some(dir) = paths.v1_memory_dir.as_deref() {
                let (current, limit) = tokio::join!(
                    fs::read_to_string(dir.join("memory.usage_in_bytes")),
                    fs::read_to_string(dir.join("memory.limit_in_bytes")),
                );
                (
                    current.ok().and_then(|value| parse_unsigned(&value)),
                    limit.ok().and_then(|value| parse_cgroup_limit(&value)),
                )
            } else {
                (None, None)
            }
        },
        host_memory_total_bytes(),
    );

    MemorySnapshot {
        available: current.is_some(),
        source: "cgroup",
        used_bytes: current,
        limit_bytes: limit,
        host_total_bytes: host_total,
        usage_percent: current.and_then(|used| memory_usage_percent(used, limit)),
    }
}

async fn media_storage_snapshot_for_path(path: &'static str) -> MediaStorageSnapshot {
    let values = tokio::task::spawn_blocking(move || statvfs_storage_values(Path::new(path)))
        .await
        .ok()
        .flatten();
    let Some((total_bytes, used_bytes, available_bytes)) = values else {
        return unavailable_media_storage(path);
    };

    MediaStorageSnapshot {
        available: true,
        source: "container-filesystem",
        path,
        total_bytes: Some(total_bytes),
        used_bytes: Some(used_bytes),
        available_bytes: Some(available_bytes),
        usage_percent: calculate_storage_usage_percent(used_bytes, total_bytes),
    }
}

fn unavailable_media_storage(path: &'static str) -> MediaStorageSnapshot {
    MediaStorageSnapshot {
        available: false,
        source: "container-filesystem",
        path,
        total_bytes: None,
        used_bytes: None,
        available_bytes: None,
        usage_percent: None,
    }
}

#[cfg(unix)]
fn statvfs_storage_values(path: &Path) -> Option<(u64, u64, u64)> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c_path` is a NUL-terminated C string and `stats` points to writable aligned memory
    // for `libc::statvfs`.
    let status = unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) };
    if status != 0 {
        return None;
    }
    // SAFETY: `libc::statvfs` returned 0, so `stats` has been initialized by the OS.
    let stats = unsafe { stats.assume_init() };
    let frsize = u128::from(stats.f_frsize);
    let bsize = u128::from(stats.f_bsize);
    let unit_bytes = if frsize > 0 { frsize } else { bsize };
    storage_bytes_from_statvfs_blocks(
        unit_bytes,
        u128::from(stats.f_blocks),
        u128::from(stats.f_bfree),
        u128::from(stats.f_bavail),
    )
}

#[cfg(not(unix))]
fn statvfs_storage_values(_path: &Path) -> Option<(u64, u64, u64)> {
    None
}

fn storage_bytes_from_statvfs_blocks(
    unit_bytes: u128,
    blocks: u128,
    bfree: u128,
    bavail: u128,
) -> Option<(u64, u64, u64)> {
    if unit_bytes == 0 || blocks == 0 {
        return None;
    }
    let total_u128 = blocks.saturating_mul(unit_bytes);
    let available_u128 = bavail.saturating_mul(unit_bytes).min(total_u128);
    let used_u128 = blocks
        .saturating_sub(bfree)
        .saturating_mul(unit_bytes)
        .min(total_u128);
    let to_u64 = |value: u128| u64::try_from(value).unwrap_or(u64::MAX);
    Some((
        to_u64(total_u128),
        to_u64(used_u128),
        to_u64(available_u128),
    ))
}

async fn cgroup_relative_path() -> Option<PathBuf> {
    let content = fs::read_to_string("/proc/self/cgroup").await.ok()?;
    let value = content.lines().find_map(|line| {
        line.strip_prefix("0::")
            .or_else(|| line.splitn(3, ':').nth(2))
    })?;
    let path = Path::new(value);
    let relative = path.strip_prefix("/").ok()?.to_path_buf();
    if relative.components().any(|component| {
        matches!(
            component,
            Component::CurDir | Component::ParentDir | Component::RootDir
        )
    }) {
        return None;
    }
    Some(relative)
}

fn parse_keyed_value(input: &str, key: &str) -> Option<u64> {
    input.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let current_key = fields.next()?;
        let value = fields.next()?;
        (current_key == key).then(|| parse_unsigned(value))?
    })
}

fn parse_meminfo_total_bytes(meminfo: &str) -> Option<u64> {
    let kib = meminfo.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == "MemTotal:").then(|| fields.next()?.parse::<u64>().ok())?
    })?;
    kib.checked_mul(1024).filter(|bytes| *bytes > 0)
}

fn parse_unsigned(input: &str) -> Option<u64> {
    input.trim().parse().ok()
}

fn process_is_member(processes: &str, pid: u32) -> bool {
    processes
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .any(|candidate| candidate == pid)
}

fn parse_cgroup_limit(input: &str) -> Option<u64> {
    let value = input.split_whitespace().next()?;
    (value != "max").then(|| value.parse().ok())?
}

fn parse_cpu_limit(input: &str) -> Option<f64> {
    let mut fields = input.split_whitespace();
    let quota = fields.next()?;
    let period = fields.next()?;
    if quota == "max" {
        return None;
    }
    parse_cpu_quota(quota, period)
}

fn parse_cpu_quota(quota: &str, period: &str) -> Option<f64> {
    let quota = quota.parse::<f64>().ok()?;
    let period = period.parse::<f64>().ok()?;
    (quota > 0.0 && period > 0.0).then_some(quota / period)
}

fn calculate_cpu_usage_percent(
    delta_usage_usec: u64,
    elapsed_usec: u64,
    capacity_cores: f64,
) -> Option<f64> {
    if elapsed_usec == 0 || capacity_cores <= 0.0 {
        return None;
    }
    Some(delta_usage_usec as f64 * 100.0 / elapsed_usec as f64 / capacity_cores)
}

fn calculate_cpu_usage_cores(delta_usage_usec: u64, elapsed_usec: u64) -> Option<f64> {
    if elapsed_usec == 0 {
        return None;
    }
    Some(delta_usage_usec as f64 / elapsed_usec as f64)
}

fn select_cpu_capacity(limit_cores: Option<f64>, visible_cores: Option<usize>) -> Option<f64> {
    limit_cores.or_else(|| visible_cores.map(|cores| cores as f64))
}

fn memory_usage_percent(used_bytes: u64, limit_bytes: Option<u64>) -> Option<f64> {
    let limit_bytes = limit_bytes.filter(|limit| *limit > 0)?;
    Some((used_bytes as f64 * 100.0 / limit_bytes as f64).min(100.0))
}

fn calculate_storage_usage_percent(used_bytes: u64, total_bytes: u64) -> Option<f64> {
    (total_bytes > 0).then(|| (used_bytes as f64 * 100.0 / total_bytes as f64).min(100.0))
}

pub fn recommended_background_concurrency(
    configured: usize,
    available_parallelism: usize,
    home_p95_ms: Option<u64>,
    container_cpu_limit: Option<f64>,
    container_memory_usage_percent: Option<f64>,
) -> usize {
    let configured = configured.max(1);
    let container_parallelism = container_cpu_limit
        .filter(|limit| limit.is_finite() && *limit > 0.0)
        .map_or(available_parallelism, |limit| {
            limit.ceil().min(usize::MAX as f64) as usize
        });
    let cpu_cap = container_parallelism.saturating_sub(1).max(1);
    let base = configured.min(cpu_cap);
    let latency_adjusted = match home_p95_ms {
        Some(value) if value >= HOME_P95_TARGET_MS => 1,
        Some(value) if value >= HOME_P95_DEGRADED_MS => base.div_ceil(2).max(1),
        _ => base,
    };
    match container_memory_usage_percent {
        Some(value) if value >= 85.0 => 1,
        Some(value) if value >= 70.0 => latency_adjusted.div_ceil(2).max(1),
        _ => latency_adjusted,
    }
}

pub fn recommended_metadata_concurrency(
    configured: usize,
    home_p95_ms: Option<u64>,
    container_memory_usage_percent: Option<f64>,
    cpu_usage_percent: Option<f64>,
    queue_claim_p95_ms: Option<u64>,
    hard_cap: usize,
) -> usize {
    let base = configured.clamp(1, hard_cap.max(1));
    let severe_pressure = cpu_usage_percent.is_some_and(|value| value >= 90.0)
        || container_memory_usage_percent.is_some_and(|value| value >= 95.0)
        || home_p95_ms.is_some_and(|value| value >= METADATA_P95_SEVERE_MS)
        || queue_claim_p95_ms.is_some_and(|value| value >= METADATA_QUEUE_CLAIM_SEVERE_MS);
    if severe_pressure {
        return base.div_ceil(4).max(1);
    }
    let degraded = cpu_usage_percent.is_some_and(|value| value >= 75.0)
        || container_memory_usage_percent.is_some_and(|value| value >= 85.0)
        || home_p95_ms.is_some_and(|value| value >= HOME_P95_TARGET_MS)
        || queue_claim_p95_ms.is_some_and(|value| value >= METADATA_QUEUE_CLAIM_DEGRADED_MS);
    if degraded {
        return base.div_ceil(2).max(1);
    }
    base
}

#[cfg(test)]
mod tests {
    use super::{
        CachedMediaStorage, CachedProbeMemory, CachedSystemResources, CpuSnapshot,
        HomeLatencySample, MEDIA_STORAGE_CACHE_TTL, MediaStorageSnapshot, MemorySnapshot,
        RESOURCE_SNAPSHOT_CACHE_TTL, ResourceMetrics, calculate_cpu_usage_cores,
        calculate_cpu_usage_percent, memory_usage_percent, parse_cgroup_limit,
        parse_meminfo_total_bytes, process_is_member, recommended_background_concurrency,
        recommended_metadata_concurrency, select_cpu_capacity, statvfs_storage_values,
        storage_bytes_from_statvfs_blocks,
    };
    use std::{
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    #[test]
    fn cgroup_max_is_an_unlimited_container_limit() {
        assert_eq!(parse_cgroup_limit("max\n"), None);
        assert_eq!(parse_cgroup_limit("1048576\n"), Some(1_048_576));
    }

    #[test]
    fn meminfo_total_is_reported_in_bytes() {
        let meminfo = "MemTotal:       16384000 kB\nMemFree:         1000 kB\n";
        assert_eq!(parse_meminfo_total_bytes(meminfo), Some(16_384_000 * 1024));
        assert_eq!(parse_meminfo_total_bytes("MemFree: 1 kB\n"), None);
        assert_eq!(parse_meminfo_total_bytes("MemTotal: nope kB\n"), None);
        assert_eq!(parse_meminfo_total_bytes("MemTotal: 0 kB\n"), None);
    }

    #[test]
    fn cpu_usage_is_normalized_to_the_container_capacity() {
        assert_eq!(
            calculate_cpu_usage_percent(200_000, 1_000_000, 2.0),
            Some(10.0)
        );
        assert_eq!(
            calculate_cpu_usage_percent(2_000_000, 1_000_000, 2.0),
            Some(100.0)
        );
    }

    #[test]
    fn cpu_usage_reports_consumed_cores_for_dashboard_display() {
        assert_eq!(calculate_cpu_usage_cores(1_800_000, 1_000_000), Some(1.8));
    }

    #[test]
    fn cpu_capacity_prefers_a_cgroup_limit_over_visible_cores() {
        assert_eq!(select_cpu_capacity(Some(2.0), Some(8)), Some(2.0));
        assert_eq!(select_cpu_capacity(None, Some(8)), Some(8.0));
        assert_eq!(select_cpu_capacity(None, None), None);
    }

    #[test]
    fn memory_usage_is_unavailable_without_a_finite_container_limit() {
        assert_eq!(memory_usage_percent(512, None), None);
        assert_eq!(memory_usage_percent(512, Some(1_024)), Some(50.0));
    }

    #[test]
    fn cgroup_membership_requires_an_exact_process_id() {
        assert!(process_is_member("100\n123\n", 123));
        assert!(!process_is_member("1230\n", 123));
    }

    #[test]
    fn statvfs_block_arithmetic_handles_normal_reserved_and_overflow_values() {
        assert_eq!(
            storage_bytes_from_statvfs_blocks(4096, 100, 60, 50),
            Some((409_600, 163_840, 204_800))
        );
        assert_eq!(storage_bytes_from_statvfs_blocks(0, 100, 50, 50), None);
        assert_eq!(storage_bytes_from_statvfs_blocks(4096, 0, 0, 0), None);
        assert_eq!(
            storage_bytes_from_statvfs_blocks(u128::from(u64::MAX), 4, 1, 1),
            Some((u64::MAX, u64::MAX, u64::MAX))
        );
    }

    #[cfg(unix)]
    #[test]
    fn statvfs_reports_live_filesystem_and_returns_none_for_missing_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (total, used, available) =
            statvfs_storage_values(dir.path()).expect("statvfs succeeds for existing directory");
        assert!(total > 0);
        assert!(used <= total);
        assert!(available <= total);
        assert_eq!(
            statvfs_storage_values(&dir.path().join("does-not-exist")),
            None
        );
    }

    #[test]
    fn system_resource_and_storage_caches_honor_ttl_and_path_invalidation() {
        let now = Instant::now();
        let system = CachedSystemResources {
            sampled_at: now,
            cpu: CpuSnapshot {
                available: false,
                source: "cgroup",
                usage_cores: None,
                capacity_cores: None,
                usage_percent: None,
                limit_cores: None,
            },
            memory: MemorySnapshot {
                available: false,
                source: "cgroup",
                used_bytes: None,
                limit_bytes: None,
                host_total_bytes: None,
                usage_percent: None,
            },
        };
        assert!(system.is_fresh_at(now + RESOURCE_SNAPSHOT_CACHE_TTL - Duration::from_millis(1)));
        assert!(!system.is_fresh_at(now + RESOURCE_SNAPSHOT_CACHE_TTL));

        let storage = CachedMediaStorage {
            sampled_at: now,
            path: PathBuf::from("/media"),
            snapshot: MediaStorageSnapshot {
                available: true,
                source: "container-filesystem",
                path: "/media",
                total_bytes: Some(100),
                used_bytes: Some(20),
                available_bytes: Some(80),
                usage_percent: Some(20.0),
            },
        };
        assert!(storage.is_fresh_for(
            Path::new("/media"),
            now + MEDIA_STORAGE_CACHE_TTL - Duration::from_millis(1),
        ));
        assert!(!storage.is_fresh_for(Path::new("/media"), now + MEDIA_STORAGE_CACHE_TTL));
        assert!(!storage.is_fresh_for(Path::new("/other"), now));
    }

    #[tokio::test]
    async fn snapshot_uncached_reflects_live_metadata_counters() {
        let metrics = ResourceMetrics::new();
        metrics.record_metadata_image_bytes(128);
        let first = metrics.snapshot().await;
        assert_eq!(first.metadata.counters["image.bytes"], 128);

        metrics.record_metadata_image_bytes(64);
        let second = metrics.snapshot().await;
        assert_eq!(second.metadata.counters["image.bytes"], 192);

        let uncached = metrics.snapshot_uncached().await;
        assert_eq!(uncached.metadata.counters["image.bytes"], 192);
    }

    #[test]
    fn home_latency_p95_keeps_only_the_recent_window() {
        let metrics = ResourceMetrics::new();
        for value in 1..=65 {
            metrics.record_home_latency(Duration::from_millis(value));
        }

        assert_eq!(metrics.home_latency_p95_ms(), Some(62));
    }

    #[tokio::test]
    async fn metadata_metrics_keep_bounded_stage_and_request_data() {
        let metrics = ResourceMetrics::new();
        metrics.record_metadata_stage("metadata.images", Duration::from_millis(10));
        metrics.record_metadata_stage("metadata.images", Duration::from_millis(20));
        metrics.record_metadata_stage("queue_claim", Duration::from_millis(300));
        metrics.record_metadata_request("metadata.images", false);
        metrics.record_metadata_request("metadata.images", true);
        metrics.record_metadata_retry("metadata.images");
        metrics.record_metadata_image_retry();
        metrics.record_metadata_image_bytes(42);
        metrics.record_metadata_cache_persist(Duration::from_millis(8), true);
        metrics.record_metadata_cache_persist(Duration::from_millis(12), false);

        let snapshot = metrics.snapshot().await;
        assert_eq!(snapshot.metadata.counters["request.images.count"], 2);
        assert_eq!(snapshot.metadata.counters["cache.hit.count"], 1);
        assert_eq!(snapshot.metadata.counters["cache.miss.count"], 1);
        assert_eq!(snapshot.metadata.counters["retry.images.count"], 1);
        assert_eq!(snapshot.metadata.counters["retry.image_download.count"], 1);
        assert_eq!(snapshot.metadata.counters["image.bytes"], 42);
        assert_eq!(snapshot.metadata.counters["cache.persist.success.count"], 1);
        assert_eq!(snapshot.metadata.counters["cache.persist.error.count"], 1);
        assert_eq!(snapshot.metadata.stage_p95_ms["images"], 20);
        assert_eq!(snapshot.metadata.stage_p95_ms["queue_claim"], 300);
        assert_eq!(snapshot.metadata.stage_p95_ms["cache_persist"], 12);
    }

    #[tokio::test]
    async fn probe_pressure_excludes_home_samples_older_than_thirty_seconds() {
        let metrics = ResourceMetrics::new();
        let now = Instant::now();
        {
            let mut samples = metrics
                .home_latency_samples
                .lock()
                .expect("home latency samples should be available");
            samples.push_back(HomeLatencySample {
                recorded_at: now - Duration::from_secs(31),
                duration_ms: 5_000,
            });
            samples.push_back(HomeLatencySample {
                recorded_at: now - Duration::from_secs(2),
                duration_ms: 250,
            });
            samples.push_back(HomeLatencySample {
                recorded_at: now - Duration::from_secs(1),
                duration_ms: 400,
            });
        }

        let pressure = metrics.probe_pressure().await;
        assert_eq!(pressure.home_p95_ms, Some(400));
    }

    #[test]
    fn probe_memory_cache_expires_after_five_seconds() {
        let now = Instant::now();
        let sample = CachedProbeMemory {
            sampled_at: now,
            usage_percent: Some(85.0),
        };

        assert!(sample.is_fresh_at(now + Duration::from_secs(4)));
        assert!(!sample.is_fresh_at(now + Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn metadata_batch_metrics_track_bounded_local_nfo_pages() {
        let metrics = ResourceMetrics::new();
        metrics.record_metadata_batch("local_nfo_page", 3, Duration::from_millis(10), true);
        metrics.record_metadata_batch("local_nfo_page", 2, Duration::from_millis(35), false);
        metrics.record_metadata_batch("item-123", 1, Duration::from_millis(1), true);

        let snapshot = metrics.snapshot().await;
        assert_eq!(snapshot.metadata.counters["batch.local_nfo_page.count"], 2);
        assert_eq!(snapshot.metadata.counters["batch.local_nfo_page.items"], 5);
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_page.max_items"],
            3
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_page.success.count"],
            1
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_page.error.count"],
            1
        );
        assert_eq!(snapshot.metadata.stage_p95_ms["local_nfo_page"], 35);
        assert!(
            !snapshot
                .metadata
                .counters
                .contains_key("batch.item-123.count")
        );
    }

    #[tokio::test]
    async fn local_nfo_actor_credit_transaction_metrics_track_inputs_and_outcomes() {
        let metrics = ResourceMetrics::new();
        metrics.record_local_nfo_actor_credit_transaction(1, 2, Duration::from_millis(10), true);
        metrics.record_local_nfo_actor_credit_transaction(2, 3, Duration::from_millis(20), false);

        let snapshot = metrics.snapshot().await;
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.count"],
            2
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.items"],
            3
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.max_items"],
            2
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.credit_entries"],
            5
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.success.count"],
            1
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.error.count"],
            1
        );
        assert_eq!(
            snapshot.metadata.stage_p95_ms["local_nfo_actor_credits_tx"],
            20
        );
    }

    #[tokio::test]
    async fn local_nfo_state_transaction_metrics_track_batch_shape_and_duration() {
        let metrics = ResourceMetrics::new();
        metrics.record_local_nfo_state_transaction(3, 2, Duration::from_millis(10), true);
        metrics.record_local_nfo_state_transaction(1, 0, Duration::from_millis(20), false);

        let snapshot = metrics.snapshot().await;
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.count"],
            2
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.items"],
            6
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.metadata_updates"],
            4
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.default_repairs"],
            2
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.max_items"],
            5
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.success.count"],
            1
        );
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_state_tx.error.count"],
            1
        );
        assert_eq!(snapshot.metadata.stage_p95_ms["local_nfo_state_tx"], 20);
    }

    #[tokio::test]
    async fn local_nfo_actor_credit_transaction_p95_uses_only_the_recent_window() {
        let metrics = ResourceMetrics::new();
        for duration_ms in 0..130 {
            metrics.record_local_nfo_actor_credit_transaction(
                1,
                1,
                Duration::from_millis(duration_ms),
                true,
            );
        }

        let snapshot = metrics.snapshot().await;
        assert_eq!(
            snapshot.metadata.counters["batch.local_nfo_actor_credits_tx.count"],
            130
        );
        assert_eq!(
            snapshot.metadata.stage_p95_ms["local_nfo_actor_credits_tx"],
            123
        );
    }

    #[test]
    fn background_concurrency_reserves_home_capacity_and_honors_limits() {
        assert_eq!(
            recommended_background_concurrency(8, 8, None, None, None),
            7
        );
        assert_eq!(
            recommended_background_concurrency(8, 8, Some(400), None, None),
            1
        );
        assert_eq!(
            recommended_background_concurrency(8, 16, None, Some(4.0), None),
            3
        );
        assert_eq!(
            recommended_background_concurrency(8, 8, None, None, Some(70.0)),
            4
        );
        assert_eq!(
            recommended_background_concurrency(8, 8, None, None, Some(85.0)),
            1
        );
    }

    #[test]
    fn metadata_concurrency_uses_io_defaults_and_backs_off_under_pressure() {
        assert_eq!(
            recommended_metadata_concurrency(4, None, None, None, None, 16),
            4
        );
        assert_eq!(
            recommended_metadata_concurrency(8, None, None, None, None, 16),
            8
        );
        assert_eq!(
            recommended_metadata_concurrency(4, Some(400), None, None, None, 16),
            2
        );
        assert_eq!(
            recommended_metadata_concurrency(8, None, Some(90.0), None, None, 16),
            4
        );
        assert_eq!(
            recommended_metadata_concurrency(8, None, None, Some(95.0), None, 16),
            2
        );
        assert_eq!(
            recommended_metadata_concurrency(16, None, None, None, None, 16),
            16
        );
        assert_eq!(
            recommended_metadata_concurrency(8, None, None, None, Some(300), 16),
            4
        );
        assert_eq!(
            recommended_metadata_concurrency(8, None, None, None, Some(1_000), 16),
            2
        );
    }
}
