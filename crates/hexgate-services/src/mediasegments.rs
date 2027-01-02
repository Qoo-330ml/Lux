//! Media Segments (Intro / Credits / Recap / Preview) resolution, Emby client injection,
//! multi-source complementary IntroDB + TheIntroDB v4 fetcher, persistent tiered circuit breaker,
//! and Stage 1B `segment_backfill_queue` worker.
//!
//! Safety & Go parity:
//! - **P0-09**: `inject_emby_media_segments` converts `ms * 10_000 -> Ticks` and merges
//!   manual season marks > local `ok` cache > upstream Emby segments.
//! - Open-ended trailing credits (`end_ms: null` from TheIntroDB v4) are normalized to
//!   `run_time_ms` (if `> start_ms`) or `start_ms + 60_000` — **NEVER** stored as `-1`.
//! - `inject_emby_chapters` injects `IntroStart`/`IntroEnd`/`CreditsStart` into Emby Item
//!   `Chapters` JSON arrays with stable tick sorting and `ChapterIndex` re-indexing.
//! - Persistent tiered circuit breaker backed by `segment_source_circuit_state`:
//!   401/403 -> `auth` (30m); 429 -> `rate_limit` (max(10m, Retry-After) <= 60m);
//!   transient >= 3 failures -> 2m / 5m / 15m / 30m; never shortens a longer open window.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use hexgate_core::config::{EmbyConfig, MediaSegmentsConfig};
use hexgate_core::{
    HexError, HostCatalogLookup, HostMediaSegmentMarker, HostSegmentsSyncCallback, Result,
};
use hexgate_db::{
    MediaSeasonIntroMarkRow, MediaSegmentRow, SegmentBackfillQueueRow,
    SegmentSourceCircuitStateRow, Store, parse_compat_timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::FromRow;

use crate::emby_client::{
    EmbyClientCache, EmbyHttpClient, EmbyItemDetail, parse_i64_safe, provider_id_ignore_case,
};

pub const TICKS_PER_MILLISECOND: i64 = 10_000;
pub const SYNTHETIC_CREDITS_DURATION_MS: i64 = 60_000;
pub const MISSING_RECHECK_TTL_SECS: i64 = 7 * 24 * 3600;

pub const TYPE_INTRO: &str = "intro";
pub const TYPE_RECAP: &str = "recap";
pub const TYPE_CREDITS: &str = "credits";
pub const TYPE_PREVIEW: &str = "preview";

pub const SOURCE_MANUAL: &str = "manual";
pub const SOURCE_INTRODB: &str = "introdb";
pub const SOURCE_TODB: &str = "todb";
pub const SOURCE_UPSTREAM: &str = "upstream";

pub const STATUS_OK: &str = "ok";
pub const STATUS_MISSING: &str = "missing";
pub const STATUS_ANOMALY: &str = "anomaly";

pub const CIRCUIT_CATEGORY_TRANSIENT: &str = "transient";
pub const CIRCUIT_CATEGORY_RATE_LIMIT: &str = "rate_limit";
pub const CIRCUIT_CATEGORY_AUTH: &str = "auth";

const TRANSIENT_FAILURE_THRESHOLD: i64 = 3;
const AUTH_OPEN_WINDOW_SECS: i64 = 30 * 60;
const RATE_LIMIT_DEFAULT_WINDOW_SECS: i64 = 10 * 60;
const RATE_LIMIT_MAX_WINDOW_SECS: i64 = 60 * 60;
const HEALTHY_SUCCESS_PERSIST_WINDOW_SECS: i64 = 30;
const MAX_SEGMENT_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const BACKFILL_MAX_ATTEMPTS: i64 = 5;
const SEGMENT_L1_CACHE_TTL: Duration = Duration::from_secs(300);
const SEGMENT_L1_CACHE_MAX_ENTRIES: usize = 8192;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SegmentLookupQuery {
    pub item_id: String,
    #[serde(default)]
    pub series_id: String,
    #[serde(default)]
    pub series_name: String,
    #[serde(default)]
    pub episode_name: String,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub season_number: i64,
    #[serde(default)]
    pub episode_number: i64,
}

/// Full episode metadata used by client injection, multi-source fetcher, and backfill worker.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SegmentItemMeta {
    pub item_id: String,
    #[serde(default)]
    pub item_type: String,
    #[serde(default)]
    pub series_id: String,
    #[serde(default)]
    pub series_key: String,
    #[serde(default)]
    pub series_name: String,
    #[serde(default)]
    pub episode_name: String,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub tvdb_id: i64,
    #[serde(default)]
    pub season_number: i64,
    #[serde(default)]
    pub episode_number: i64,
    #[serde(default)]
    pub run_time_ms: i64,
}

impl SegmentItemMeta {
    pub fn canonical_series_key(&self) -> String {
        if !self.series_key.trim().is_empty() {
            return self.series_key.trim().to_owned();
        }
        if self.tmdb_id > 0 {
            return format!("tmdb:{}", self.tmdb_id);
        }
        let imdb = normalize_imdb_id(&self.imdb_id);
        if !imdb.is_empty() {
            return format!("imdb:{imdb}");
        }
        if self.tvdb_id > 0 {
            return format!("tvdb:{}", self.tvdb_id);
        }
        if !self.series_id.trim().is_empty() {
            return format!("emby:{}", self.series_id.trim());
        }
        String::new()
    }

    pub fn candidate_series_keys(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |s: String| {
            let t = s.trim();
            if !t.is_empty() && seen.insert(t.to_owned()) {
                out.push(t.to_owned());
            }
        };
        add(self.series_key.clone());
        if self.tmdb_id > 0 {
            add(format!("tmdb:{}", self.tmdb_id));
        }
        let imdb = normalize_imdb_id(&self.imdb_id);
        if !imdb.is_empty() {
            add(format!("imdb:{imdb}"));
        }
        if self.tvdb_id > 0 {
            add(format!("tvdb:{}", self.tvdb_id));
        }
        if !self.series_id.trim().is_empty() {
            add(format!("emby:{}", self.series_id.trim()));
            add(self.series_id.trim().to_owned());
        }
        out
    }

    pub fn can_fetch_external(&self) -> bool {
        self.season_number > 0
            && self.episode_number > 0
            && (!normalize_imdb_id(&self.imdb_id).is_empty()
                || self.tmdb_id > 0
                || self.tvdb_id > 0)
    }

    pub fn from_lookup_query(q: &SegmentLookupQuery) -> Self {
        Self {
            item_id: q.item_id.clone(),
            item_type: "Episode".into(),
            series_id: q.series_id.clone(),
            series_key: String::new(),
            series_name: q.series_name.clone(),
            episode_name: q.episode_name.clone(),
            imdb_id: q.imdb_id.clone(),
            tmdb_id: q.tmdb_id,
            tvdb_id: 0,
            season_number: q.season_number,
            episode_number: q.episode_number,
            run_time_ms: 0,
        }
    }
}

/// Emby `/MediaSegments/{item_id}` single segment item (`Ticks = ms * 10_000`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmbySegmentItem {
    #[serde(rename = "Id", default)]
    pub id: String,
    #[serde(rename = "ItemId", default)]
    pub item_id: String,
    #[serde(rename = "Type", default)]
    pub segment_type: String,
    #[serde(rename = "StartTicks", default)]
    pub start_ticks: i64,
    #[serde(rename = "EndTicks", default)]
    pub end_ticks: i64,
}

/// Emby `/MediaSegments/{item_id}` JSON envelope.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmbySegmentsResponse {
    #[serde(rename = "Items", default)]
    pub items: Vec<EmbySegmentItem>,
    #[serde(rename = "TotalRecordCount", default)]
    pub total_record_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolvedSegment {
    pub item_id: String,
    pub segment_type: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub source: String,
    pub confidence: f64,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub anomaly_reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolveSegmentsResult {
    pub segments: Vec<ResolvedSegment>,
    pub emby_items: Vec<EmbySegmentItem>,
    /// `manual` | `local` | `merged` | `upstream` | `empty`
    pub source_tag: String,
    pub needs_backfill: bool,
    #[serde(default)]
    pub has_expired_missing: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SegmentFetchResult {
    pub segments: Vec<ResolvedSegment>,
    pub tried_sources: Vec<String>,
    pub skipped_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SeasonIntroMarkRow {
    pub id: i64,
    pub series_key: String,
    pub series_name: String,
    pub tmdb_id: i64,
    pub season_number: i64,
    pub from_episode: i64,
    pub intro_start_ms: i64,
    pub intro_end_ms: i64,
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentStatusSummary {
    pub total_segments: i64,
    pub total_season_marks: i64,
    pub open_circuits: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackfillRunOutcome {
    pub item_id: String,
    pub status: String,
    pub saved_segments: usize,
    pub wrote_missing: bool,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedExternalIds {
    pub imdb_id: String,
    pub tmdb_id: i64,
    pub tvdb_id: i64,
    pub from_parent_series: bool,
}

#[derive(Debug, Clone)]
struct CircuitState {
    open_until: Option<Instant>,
}

#[derive(Clone)]
pub struct MediaSegmentsService {
    store: Store,
    http: Arc<RwLock<reqwest::Client>>,
    config: Arc<RwLock<MediaSegmentsConfig>>,
    emby_cfg: Arc<RwLock<Option<EmbyConfig>>>,
    emby_client_cache: EmbyClientCache,
    host_catalog: Arc<RwLock<Option<Arc<dyn HostCatalogLookup>>>>,
    host_segments_callback: Arc<RwLock<Option<Arc<dyn HostSegmentsSyncCallback>>>>,
    circuits: Arc<DashMap<String, CircuitState>>,
    segment_cache: Arc<DashMap<String, (Vec<MediaSegmentRow>, Instant)>>,
    season_intro_marks_cache: Arc<RwLock<Option<Arc<Vec<MediaSeasonIntroMarkRow>>>>>,
}

impl MediaSegmentsService {
    pub fn new(store: Store) -> Self {
        let http = build_segment_http_client(None);
        Self {
            store,
            http: Arc::new(RwLock::new(http)),
            config: Arc::new(RwLock::new(MediaSegmentsConfig::default())),
            emby_cfg: Arc::new(RwLock::new(None)),
            emby_client_cache: EmbyClientCache::new(),
            host_catalog: Arc::new(RwLock::new(None)),
            host_segments_callback: Arc::new(RwLock::new(None)),
            circuits: Arc::new(DashMap::new()),
            segment_cache: Arc::new(DashMap::new()),
            season_intro_marks_cache: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_host_catalog(&self, bridge: Option<Arc<dyn HostCatalogLookup>>) {
        if let Ok(mut g) = self.host_catalog.write() {
            *g = bridge;
        }
    }

    pub fn host_catalog(&self) -> Option<Arc<dyn HostCatalogLookup>> {
        self.host_catalog.read().ok().and_then(|g| g.clone())
    }

    pub fn set_host_segments_callback(&self, bridge: Option<Arc<dyn HostSegmentsSyncCallback>>) {
        if let Ok(mut g) = self.host_segments_callback.write() {
            *g = bridge;
        }
    }

    pub fn host_segments_callback(&self) -> Option<Arc<dyn HostSegmentsSyncCallback>> {
        self.host_segments_callback
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    async fn load_host_item_meta(&self, item_id: &str) -> Option<SegmentItemMeta> {
        let catalog = self.host_catalog()?;
        let info = catalog.get_item_segment_metadata(item_id).await.ok()??;
        let tmdb_id = info.series_tmdb_id.or(info.tmdb_id).unwrap_or(0);
        let imdb_id = info
            .series_imdb_id
            .as_deref()
            .or(info.imdb_id.as_deref())
            .map(normalize_imdb_id)
            .unwrap_or_default();
        let mut meta = SegmentItemMeta {
            item_id: info.item_id,
            item_type: info.item_type,
            series_id: info.series_id.unwrap_or_default(),
            series_key: String::new(),
            series_name: info.series_name.unwrap_or_default(),
            episode_name: info.title,
            imdb_id,
            tmdb_id,
            tvdb_id: 0,
            season_number: info.season_number.map(i64::from).unwrap_or(0),
            episode_number: info.episode_number.map(i64::from).unwrap_or(0),
            run_time_ms: info
                .runtime_ticks
                .map(|t| t / TICKS_PER_MILLISECOND)
                .unwrap_or(0),
        };
        meta.series_key = meta.canonical_series_key();
        Some(meta)
    }

    async fn notify_host_segments_saved(
        &self,
        item_id: &str,
        tmdb_id: i64,
        season_number: Option<i32>,
        episode_number: Option<i32>,
        rows: &[MediaSegmentRow],
    ) {
        let Some(callback) = self.host_segments_callback() else {
            return;
        };
        let markers: Vec<HostMediaSegmentMarker> = rows
            .iter()
            .filter(|r| r.status == STATUS_OK && r.end_ms > r.start_ms && r.start_ms >= 0)
            .map(|r| HostMediaSegmentMarker {
                segment_type: r.segment_type.clone(),
                start_ms: r.start_ms,
                end_ms: r.end_ms,
                confidence: r.confidence,
            })
            .collect();
        if markers.is_empty() {
            return;
        }
        if let Err(err) = callback
            .on_segments_saved(
                Some(item_id),
                tmdb_id,
                season_number,
                episode_number,
                &markers,
            )
            .await
        {
            tracing::debug!(
                item_id = %item_id,
                error = %err,
                "best-effort host segments sync callback failed"
            );
        }
    }

    pub async fn enqueue_backfill(
        &self,
        meta: &SegmentItemMeta,
        reason: &str,
        priority: i64,
        force_reset: bool,
    ) -> Result<()> {
        MediaSegmentBackfillWorker::new(self.clone())
            .enqueue(meta, reason, priority, force_reset)
            .await
    }

    pub fn with_config(self, cfg: MediaSegmentsConfig, proxy_url: Option<&str>) -> Self {
        self.update_config(cfg, proxy_url);
        self
    }

    pub fn with_emby_config(self, cfg: EmbyConfig) -> Self {
        self.update_emby_config(cfg);
        self
    }

    /// Hot-reload Emby connection config without rebuilding `MediaSegmentsService`.
    pub fn update_emby_config(&self, cfg: EmbyConfig) {
        if let Ok(mut g) = self.emby_cfg.write() {
            *g = Some(cfg);
        }
        self.emby_client_cache.clear();
    }

    pub fn clear_emby_config(&self) {
        if let Ok(mut g) = self.emby_cfg.write() {
            *g = None;
        }
        self.emby_client_cache.clear();
    }

    pub fn emby_config(&self) -> Option<EmbyConfig> {
        self.emby_cfg.read().ok().and_then(|g| g.clone())
    }

    pub fn update_config(&self, cfg: MediaSegmentsConfig, proxy_url: Option<&str>) {
        if let Ok(mut g) = self.config.write() {
            *g = cfg;
        }
        if let Ok(mut h) = self.http.write() {
            *h = build_segment_http_client(proxy_url);
        }
    }

    pub fn config(&self) -> MediaSegmentsConfig {
        self.config.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    fn http_client(&self) -> reqwest::Client {
        self.http
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| build_segment_http_client(None))
    }

    fn emby_client(&self) -> Option<Arc<EmbyHttpClient>> {
        let cfg = self.emby_cfg.read().ok()?.clone()?;
        self.emby_client_cache.get_or_build(&cfg)
    }

    /// Invalidate the in-memory `media_season_intro_marks` snapshot cache.
    pub fn invalidate_season_intro_marks_cache(&self) {
        if let Ok(mut g) = self.season_intro_marks_cache.write() {
            *g = None;
        }
    }

    async fn cached_season_intro_marks(&self) -> Result<Arc<Vec<MediaSeasonIntroMarkRow>>> {
        if let Ok(g) = self.season_intro_marks_cache.read()
            && let Some(cached) = g.as_ref()
        {
            return Ok(Arc::clone(cached));
        }
        let marks = Arc::new(self.store.list_season_intro_marks().await?);
        if let Ok(mut g) = self.season_intro_marks_cache.write() {
            *g = Some(Arc::clone(&marks));
        }
        Ok(marks)
    }

    /// Match the best manual season intro mark using the in-memory cached mark list
    /// (zero SQL queries on cache hit; invalidated on every upsert/delete).
    pub async fn match_season_intro_mark_cached(
        &self,
        series_keys: &[String],
        tmdb_id: i64,
        season_number: i64,
        episode_number: i64,
    ) -> Result<Option<MediaSeasonIntroMarkRow>> {
        if season_number <= 0 || episode_number <= 0 {
            return Ok(None);
        }
        let clean_keys: Vec<&str> = series_keys
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if clean_keys.is_empty() && tmdb_id <= 0 {
            return Ok(None);
        }
        let marks = self.cached_season_intro_marks().await?;
        let mut best: Option<&MediaSeasonIntroMarkRow> = None;
        for m in marks.iter() {
            if m.season_number != season_number || m.from_episode > episode_number {
                continue;
            }
            let matched = (tmdb_id > 0 && m.tmdb_id == tmdb_id)
                || clean_keys.iter().any(|k| *k == m.series_key);
            if !matched {
                continue;
            }
            let replace = match best {
                None => true,
                Some(b) => {
                    m.from_episode > b.from_episode
                        || (m.from_episode == b.from_episode && m.updated_at > b.updated_at)
                }
            };
            if replace {
                best = Some(m);
            }
        }
        Ok(best.cloned())
    }

    fn l1_get(&self, item_id: &str) -> Option<Vec<MediaSegmentRow>> {
        let key = item_id.trim();
        if key.is_empty() {
            return None;
        }
        if let Some(entry) = self.segment_cache.get(key) {
            if entry.1.elapsed() < SEGMENT_L1_CACHE_TTL {
                return Some(entry.0.clone());
            }
            drop(entry);
            self.segment_cache.remove(key);
        }
        None
    }

    fn l1_put(&self, item_id: String, rows: Vec<MediaSegmentRow>) {
        let key = item_id.trim();
        if key.is_empty() {
            return;
        }
        if self.segment_cache.len() >= SEGMENT_L1_CACHE_MAX_ENTRIES {
            self.segment_cache
                .retain(|_, (_, ts)| ts.elapsed() < SEGMENT_L1_CACHE_TTL);
            if self.segment_cache.len() >= SEGMENT_L1_CACHE_MAX_ENTRIES {
                let to_drop: Vec<String> = self
                    .segment_cache
                    .iter()
                    .take(SEGMENT_L1_CACHE_MAX_ENTRIES / 4)
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.segment_cache.remove(&k);
                }
            }
        }
        self.segment_cache
            .insert(key.to_owned(), (rows, Instant::now()));
    }

    pub fn invalidate_item_cache(&self, item_id: &str) {
        let key = item_id.trim();
        if !key.is_empty() {
            self.segment_cache.remove(key);
        }
    }

    pub fn clear_segment_cache(&self) {
        self.segment_cache.clear();
        self.invalidate_season_intro_marks_cache();
    }

    /// Batch-fetch media segments for multiple Emby `item_ids`:
    /// - Serves L1 in-memory TTL cache hits without hitting SQLite.
    /// - Queries all misses in a SINGLE batched call via `Store::list_media_segments_for_items`,
    ///   eliminating N+1 SQL queries in the Emby proxy.
    pub async fn get_segments_batch(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<MediaSegmentRow>>> {
        let mut out: HashMap<String, Vec<MediaSegmentRow>> = HashMap::new();
        let mut misses: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for raw in item_ids {
            let id = raw.trim();
            if id.is_empty() || !seen.insert(id.to_owned()) {
                continue;
            }
            if let Some(hit) = self.l1_get(id) {
                if !hit.is_empty() {
                    out.insert(id.to_owned(), hit);
                }
            } else {
                misses.push(id.to_owned());
            }
        }

        if !misses.is_empty() {
            let mut fetched = self.store.list_media_segments_for_items(&misses).await?;
            for id in misses {
                let rows = fetched.remove(&id).unwrap_or_default();
                self.l1_put(id.clone(), rows.clone());
                if !rows.is_empty() {
                    out.insert(id, rows);
                }
            }
        }

        Ok(out)
    }

    /// Resolve episode external IDs (`imdb_id`, `tmdb_id`, `tvdb_id`), unconditionally preferring
    /// parent Series `ProviderIds` via `get_item_detail(&series_id)` whenever `series_id` is
    /// non-empty (overwriting episode-level IDs so IntroDB/TheIntroDB lookups target the Series).
    pub async fn resolve_episode_external_ids(
        &self,
        item: &EmbyItemDetail,
    ) -> Result<ResolvedExternalIds> {
        let mut imdb_id = normalize_imdb_id(&provider_id_ignore_case(&item.provider_ids, "Imdb"));
        let mut tmdb_id = parse_i64_safe(&provider_id_ignore_case(&item.provider_ids, "Tmdb"));
        let mut tvdb_id = parse_i64_safe(&provider_id_ignore_case(&item.provider_ids, "Tvdb"));
        let mut from_parent_series = false;

        let series_id = item.series_id.trim();
        if !series_id.is_empty() {
            if let Some(host_meta) = self.load_host_item_meta(&item.id).await {
                if !host_meta.imdb_id.is_empty() {
                    imdb_id = host_meta.imdb_id;
                    from_parent_series = true;
                }
                if host_meta.tmdb_id > 0 {
                    tmdb_id = host_meta.tmdb_id;
                    from_parent_series = true;
                }
            } else if let Some(emby) = self.emby_client()
                && let Some(series) = emby.get_item_detail(series_id).await?
            {
                let parent_imdb =
                    normalize_imdb_id(&provider_id_ignore_case(&series.provider_ids, "Imdb"));
                if !parent_imdb.is_empty() {
                    imdb_id = parent_imdb;
                    from_parent_series = true;
                }
                let parent_tmdb =
                    parse_i64_safe(&provider_id_ignore_case(&series.provider_ids, "Tmdb"));
                if parent_tmdb > 0 {
                    tmdb_id = parent_tmdb;
                    from_parent_series = true;
                }
                let parent_tvdb =
                    parse_i64_safe(&provider_id_ignore_case(&series.provider_ids, "Tvdb"));
                if parent_tvdb > 0 {
                    tvdb_id = parent_tvdb;
                    from_parent_series = true;
                }
            }
        }

        Ok(ResolvedExternalIds {
            imdb_id,
            tmdb_id,
            tvdb_id,
            from_parent_series,
        })
    }

    async fn load_item_segments_cached(&self, item_id: &str) -> Result<Vec<MediaSegmentRow>> {
        let id = item_id.trim();
        if id.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(hit) = self.l1_get(id) {
            return Ok(hit);
        }
        let rows = self.store.get_media_segments(id).await?;
        self.l1_put(id.to_owned(), rows.clone());
        Ok(rows)
    }

    /// Return cached DB segments or fetch from season manual marks / IntroDB / TheIntroDB v4.
    pub async fn get_or_fetch(&self, query: &SegmentLookupQuery) -> Result<Vec<MediaSegmentRow>> {
        let existing = self.load_item_segments_cached(&query.item_id).await?;
        let ok_existing: Vec<MediaSegmentRow> = existing
            .iter()
            .filter(|r| r.status == STATUS_OK && r.end_ms > r.start_ms)
            .cloned()
            .collect();
        if !ok_existing.is_empty() {
            return Ok(ok_existing);
        }

        // Respect 7-day `missing` negative cache.
        let now = Utc::now();
        if existing.iter().any(|r| {
            r.status == STATUS_MISSING
                && parse_compat_timestamp(&r.checked_at)
                    .is_some_and(|ts| (now - ts).num_seconds() < MISSING_RECHECK_TTL_SECS)
        }) {
            return Ok(Vec::new());
        }

        let meta = SegmentItemMeta::from_lookup_query(query);
        let series_key = if !query.series_id.is_empty() {
            query.series_id.clone()
        } else if query.tmdb_id > 0 {
            format!("tmdb:{}", query.tmdb_id)
        } else {
            String::new()
        };

        // Check season-level manual override marks first (zero external requests).
        if (!series_key.is_empty() || query.tmdb_id > 0)
            && query.season_number > 0
            && let Some(mark) = self
                .find_season_intro_mark(
                    &meta.candidate_series_keys(),
                    query.tmdb_id,
                    query.season_number,
                    query.episode_number.max(1),
                )
                .await?
        {
            let now_iso = now.to_rfc3339();
            let row = MediaSegmentRow {
                id: 0,
                item_id: query.item_id.clone(),
                segment_type: TYPE_INTRO.into(),
                series_id: query.series_id.clone(),
                series_key: format!("{series_key}:S{}", query.season_number),
                series_name: query.series_name.clone(),
                episode_name: query.episode_name.clone(),
                imdb_id: query.imdb_id.clone(),
                tmdb_id: query.tmdb_id,
                season_number: query.season_number,
                episode_number: query.episode_number,
                start_ms: mark.0,
                end_ms: mark.1,
                source: "manual_season".into(),
                confidence: 1.0,
                status: STATUS_OK.into(),
                anomaly_reason: String::new(),
                checked_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            };
            self.store.upsert_media_segment(&row).await?;
            self.invalidate_item_cache(&query.item_id);
            self.notify_host_segments_saved(
                &query.item_id,
                query.tmdb_id,
                i32::try_from(query.season_number).ok(),
                i32::try_from(query.episode_number).ok(),
                std::slice::from_ref(&row),
            )
            .await;
            return Ok(vec![row]);
        }

        let fetch_res = self.fetch_episode_segments(&meta).await;
        let (saved, _) = self.persist_fetch_result(&meta, &fetch_res).await?;
        if saved {
            return Ok(self
                .load_item_segments_cached(&query.item_id)
                .await?
                .into_iter()
                .filter(|r| r.status == STATUS_OK)
                .collect());
        }
        Ok(Vec::new())
    }

    // -------------------------------------------------------------------------
    // Client Response Injection (P0-09): `/MediaSegments/{id}` & `Chapters`
    // -------------------------------------------------------------------------

    /// Merge segments by priority:
    /// 1. Manual season override mark (`media_season_intro_marks`) overrides `intro`.
    /// 2. Local cached valid segments (`media_segments` with `status == "ok"`).
    /// 3. Upstream Emby segments filling remaining segment types.
    ///
    /// Converts all timestamps to `Ticks = ms * 10_000` and respects 7-day `missing` negative cache.
    pub async fn resolve_for_item(
        &self,
        meta: &SegmentItemMeta,
        upstream: &[EmbySegmentItem],
    ) -> Result<ResolveSegmentsResult> {
        let now = Utc::now();
        let mut by_type: BTreeMap<String, ResolvedSegment> = BTreeMap::new();
        let mut has_manual = false;
        let mut has_local = false;
        let mut has_non_missing_row = false;
        let mut has_fresh_missing = false;
        let mut has_expired_missing = false;

        // 1. Manual season intro mark (highest priority, served from in-memory cache)
        if meta.season_number > 0
            && meta.episode_number > 0
            && let Some(mark) = self
                .match_season_intro_mark_cached(
                    &meta.candidate_series_keys(),
                    meta.tmdb_id,
                    meta.season_number,
                    meta.episode_number,
                )
                .await?
            && mark.intro_end_ms > mark.intro_start_ms
        {
            by_type.insert(
                TYPE_INTRO.to_owned(),
                ResolvedSegment {
                    item_id: meta.item_id.clone(),
                    segment_type: TYPE_INTRO.to_owned(),
                    start_ms: mark.intro_start_ms,
                    end_ms: mark.intro_end_ms,
                    source: SOURCE_MANUAL.to_owned(),
                    confidence: 1.0,
                    status: STATUS_OK.to_owned(),
                    anomaly_reason: String::new(),
                },
            );
            has_manual = true;
        }

        // 2. Local DB segments (served through bounded L1 TTL cache)
        if !meta.item_id.trim().is_empty() {
            let rows = self.load_item_segments_cached(&meta.item_id).await?;
            for row in rows {
                if row.status == STATUS_MISSING {
                    if let Some(ts) = parse_compat_timestamp(&row.checked_at) {
                        if (now - ts).num_seconds() < MISSING_RECHECK_TTL_SECS {
                            has_fresh_missing = true;
                        } else {
                            has_expired_missing = true;
                        }
                    } else {
                        has_expired_missing = true;
                    }
                    continue;
                }
                has_non_missing_row = true;
                if row.status != STATUS_OK || row.end_ms <= row.start_ms {
                    continue;
                }
                let norm = normalize_segment_type(&row.segment_type);
                if norm.is_empty() || by_type.contains_key(&norm) {
                    continue;
                }
                by_type.insert(
                    norm.clone(),
                    ResolvedSegment {
                        item_id: meta.item_id.clone(),
                        segment_type: norm,
                        start_ms: row.start_ms,
                        end_ms: row.end_ms,
                        source: row.source,
                        confidence: row.confidence,
                        status: STATUS_OK.to_owned(),
                        anomaly_reason: String::new(),
                    },
                );
                has_local = true;
            }
        }

        // 3. Upstream Emby segments
        let mut has_upstream = false;
        for up in upstream {
            let norm = normalize_segment_type(&up.segment_type);
            if norm.is_empty() || by_type.contains_key(&norm) {
                continue;
            }
            let start_ms = up.start_ticks / TICKS_PER_MILLISECOND;
            let end_ms = up.end_ticks / TICKS_PER_MILLISECOND;
            if end_ms <= start_ms {
                continue;
            }
            let item_id = if !up.item_id.trim().is_empty() {
                up.item_id.clone()
            } else {
                meta.item_id.clone()
            };
            by_type.insert(
                norm.clone(),
                ResolvedSegment {
                    item_id,
                    segment_type: norm,
                    start_ms,
                    end_ms,
                    source: SOURCE_UPSTREAM.to_owned(),
                    confidence: 1.0,
                    status: STATUS_OK.to_owned(),
                    anomaly_reason: String::new(),
                },
            );
            has_upstream = true;
        }

        let mut segments: Vec<ResolvedSegment> = by_type.into_values().collect();
        segments.sort_by(|a, b| {
            a.start_ms
                .cmp(&b.start_ms)
                .then_with(|| a.segment_type.cmp(&b.segment_type))
        });

        let emby_items: Vec<EmbySegmentItem> = segments
            .iter()
            .map(|seg| EmbySegmentItem {
                id: format!("hg-{}-{}", seg.item_id, seg.segment_type),
                item_id: seg.item_id.clone(),
                segment_type: to_emby_segment_type(&seg.segment_type).to_owned(),
                start_ticks: seg.start_ms * TICKS_PER_MILLISECOND,
                end_ticks: seg.end_ms * TICKS_PER_MILLISECOND,
            })
            .collect();

        let source_tag = if (has_manual || has_local) && has_upstream {
            "merged"
        } else if has_manual {
            "manual"
        } else if has_local {
            "local"
        } else if has_upstream {
            "upstream"
        } else {
            "empty"
        }
        .to_owned();

        let needs_backfill =
            meta.can_fetch_external() && !has_local && !has_fresh_missing && !has_non_missing_row;

        Ok(ResolveSegmentsResult {
            segments,
            emby_items,
            source_tag,
            needs_backfill,
            has_expired_missing,
        })
    }

    /// Parse upstream Emby `/MediaSegments/{item_id}` JSON, merge with manual & local segments,
    /// and produce the injected `EmbySegmentsResponse` (`StartTicks`/`EndTicks` = `ms * 10_000`).
    pub async fn inject_emby_media_segments(
        &self,
        meta: &SegmentItemMeta,
        upstream_json: &Value,
    ) -> Result<(EmbySegmentsResponse, ResolveSegmentsResult)> {
        let upstream_items: Vec<EmbySegmentItem> = upstream_json
            .get("Items")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let resolved = self.resolve_for_item(meta, &upstream_items).await?;
        let resp = EmbySegmentsResponse {
            total_record_count: resolved.emby_items.len(),
            items: resolved.emby_items.clone(),
        };
        Ok((resp, resolved))
    }

    // -------------------------------------------------------------------------
    // Multi-Source Complementary Fetcher (IntroDB + TheIntroDB v4) & Persistence
    // -------------------------------------------------------------------------

    /// Fetch episode segments from IntroDB -> TheIntroDB v4 (complementary merge, e.g. Intro from
    /// IntroDB + Credits from TODB), respecting persistent tiered circuit breaker state.
    pub async fn fetch_episode_segments(&self, meta: &SegmentItemMeta) -> SegmentFetchResult {
        let mut res = SegmentFetchResult::default();
        if !meta.can_fetch_external() {
            return res;
        }
        let cfg = self.config();
        if !cfg.enabled {
            return res;
        }
        let now = Utc::now();
        let mut by_type: BTreeMap<String, ResolvedSegment> = BTreeMap::new();

        // 1. Primary source: IntroDB (requires imdb_id)
        if cfg.introdb_enabled && !normalize_imdb_id(&meta.imdb_id).is_empty() {
            if self.allow_source(SOURCE_INTRODB, now).await {
                res.tried_sources.push(SOURCE_INTRODB.to_owned());
                match self.fetch_from_introdb(&cfg, meta, now).await {
                    Ok(segs) => {
                        for seg in segs {
                            by_type.insert(seg.segment_type.clone(), seg);
                        }
                    }
                    Err(e) => {
                        res.transient_error = Some(e.to_string());
                    }
                }
            } else {
                res.skipped_sources.push(SOURCE_INTRODB.to_owned());
            }
        }

        // 2. Complementary source: TheIntroDB v4 (runs when empty OR missing intro or credits)
        let needs_more = by_type.is_empty()
            || !by_type.contains_key(TYPE_INTRO)
            || !by_type.contains_key(TYPE_CREDITS);
        if needs_more
            && cfg.is_todb_enabled()
            && (meta.tvdb_id > 0
                || meta.tmdb_id > 0
                || !normalize_imdb_id(&meta.imdb_id).is_empty())
        {
            if self.allow_source(SOURCE_TODB, now).await {
                res.tried_sources.push(SOURCE_TODB.to_owned());
                match self.fetch_from_todb(&cfg, meta, now).await {
                    Ok(segs) => {
                        for seg in segs {
                            by_type.entry(seg.segment_type.clone()).or_insert(seg);
                        }
                    }
                    Err(e) => {
                        if res.transient_error.is_none() {
                            res.transient_error = Some(e.to_string());
                        }
                    }
                }
            } else {
                res.skipped_sources.push(SOURCE_TODB.to_owned());
            }
        }

        for kind in [TYPE_RECAP, TYPE_INTRO, TYPE_CREDITS, TYPE_PREVIEW] {
            if let Some(seg) = by_type.remove(kind) {
                res.segments.push(seg);
            }
        }
        res
    }

    /// Persist a `SegmentFetchResult` to `media_segments`:
    /// - Replaces item rows via Stage 1B `Store::replace_item_media_segments` when segments were found.
    /// - Writes a `status="missing", source="none"` negative cache row when sources were tried cleanly
    ///   without transient errors.
    pub async fn persist_fetch_result(
        &self,
        meta: &SegmentItemMeta,
        res: &SegmentFetchResult,
    ) -> Result<(bool, bool)> {
        let item_id = meta.item_id.trim();
        if item_id.is_empty() {
            return Ok((false, false));
        }
        let now_iso = Utc::now().to_rfc3339();
        let series_key = meta.canonical_series_key();
        if !res.segments.is_empty() {
            let rows: Vec<MediaSegmentRow> = res
                .segments
                .iter()
                .map(|seg| MediaSegmentRow {
                    id: 0,
                    item_id: item_id.to_owned(),
                    segment_type: seg.segment_type.clone(),
                    series_id: meta.series_id.clone(),
                    series_key: series_key.clone(),
                    series_name: meta.series_name.clone(),
                    episode_name: meta.episode_name.clone(),
                    imdb_id: normalize_imdb_id(&meta.imdb_id),
                    tmdb_id: meta.tmdb_id,
                    season_number: meta.season_number,
                    episode_number: meta.episode_number,
                    start_ms: seg.start_ms,
                    end_ms: seg.end_ms,
                    source: seg.source.clone(),
                    confidence: seg.confidence,
                    status: seg.status.clone(),
                    anomaly_reason: seg.anomaly_reason.clone(),
                    checked_at: now_iso.clone(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                })
                .collect();
            self.store
                .replace_item_media_segments(item_id, &rows)
                .await?;
            self.invalidate_item_cache(item_id);
            self.notify_host_segments_saved(
                item_id,
                meta.tmdb_id,
                i32::try_from(meta.season_number).ok(),
                i32::try_from(meta.episode_number).ok(),
                &rows,
            )
            .await;
            return Ok((true, false));
        }

        if !res.tried_sources.is_empty() && res.transient_error.is_none() {
            let sentinel = MediaSegmentRow {
                id: 0,
                item_id: item_id.to_owned(),
                segment_type: TYPE_INTRO.to_owned(),
                series_id: meta.series_id.clone(),
                series_key,
                series_name: meta.series_name.clone(),
                episode_name: meta.episode_name.clone(),
                imdb_id: normalize_imdb_id(&meta.imdb_id),
                tmdb_id: meta.tmdb_id,
                season_number: meta.season_number,
                episode_number: meta.episode_number,
                start_ms: 0,
                end_ms: 0,
                source: "none".into(),
                confidence: 0.0,
                status: STATUS_MISSING.to_owned(),
                anomaly_reason: String::new(),
                checked_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            };
            self.store.upsert_media_segment(&sentinel).await?;
            self.invalidate_item_cache(item_id);
            return Ok((false, true));
        }

        Ok((false, false))
    }

    async fn fetch_from_introdb(
        &self,
        cfg: &MediaSegmentsConfig,
        meta: &SegmentItemMeta,
        now: DateTime<Utc>,
    ) -> Result<Vec<ResolvedSegment>> {
        let imdb = normalize_imdb_id(&meta.imdb_id);
        if imdb.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!(
            "{}/segments?imdb_id={}&season={}&episode={}",
            cfg.effective_introdb_base_url(),
            urlencoding::encode(&imdb),
            meta.season_number,
            meta.episode_number
        );
        let resp = match self
            .http_client()
            .get(&url)
            .header("Accept", "application/json")
            .header("User-Agent", "Hexgate-MediaSegments/1.0")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let msg = e.to_string();
                let _ = self
                    .record_circuit_failure(SOURCE_INTRODB, 0, &msg, None, now)
                    .await;
                return Err(HexError::Network(msg));
            }
        };
        let status = resp.status().as_u16();
        if status == 404 || status == 204 {
            let _ = self.record_circuit_success(SOURCE_INTRODB, now).await;
            return Ok(Vec::new());
        }
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| parse_retry_after(s, now));
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                let msg = e.to_string();
                let _ = self
                    .record_circuit_failure(SOURCE_INTRODB, status as i64, &msg, retry_after, now)
                    .await;
                return Err(HexError::Network(msg));
            }
        };
        let body = &bytes[..bytes.len().min(MAX_SEGMENT_RESPONSE_BYTES)];
        if !(200..300).contains(&status) {
            let snippet = String::from_utf8_lossy(&body[..body.len().min(160)])
                .trim()
                .to_owned();
            let msg = format!("IntroDB HTTP {status}: {snippet}");
            let _ = self
                .record_circuit_failure(SOURCE_INTRODB, status as i64, &msg, retry_after, now)
                .await;
            return Err(HexError::Upstream {
                code: status as i64,
                message: msg,
            });
        }
        let _ = self.record_circuit_success(SOURCE_INTRODB, now).await;
        let json_val: Value = serde_json::from_slice(body)
            .map_err(|e| HexError::Parse(format!("introdb json parse error: {e}")))?;
        Ok(parse_external_segments_resolved(
            &json_val,
            &meta.item_id,
            SOURCE_INTRODB,
            meta.run_time_ms,
        ))
    }

    async fn fetch_from_todb(
        &self,
        cfg: &MediaSegmentsConfig,
        meta: &SegmentItemMeta,
        now: DateTime<Utc>,
    ) -> Result<Vec<ResolvedSegment>> {
        let endpoint = build_todb_endpoint(cfg.effective_theintrodb_base_url(), meta);
        let mut req = self
            .http_client()
            .get(&endpoint)
            .header("Accept", "application/json")
            .header("User-Agent", "Hexgate-MediaSegments/1.0");
        let api_key = cfg.todb_api_key.trim();
        if !api_key.is_empty() {
            req = req
                .header("Authorization", format!("Bearer {api_key}"))
                .header("X-API-Key", api_key);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let msg = e.to_string();
                let _ = self
                    .record_circuit_failure(SOURCE_TODB, 0, &msg, None, now)
                    .await;
                return Err(HexError::Network(msg));
            }
        };
        let status = resp.status().as_u16();
        if status == 404 || status == 204 {
            let _ = self.record_circuit_success(SOURCE_TODB, now).await;
            return Ok(Vec::new());
        }
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| parse_retry_after(s, now));
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                let msg = e.to_string();
                let _ = self
                    .record_circuit_failure(SOURCE_TODB, status as i64, &msg, retry_after, now)
                    .await;
                return Err(HexError::Network(msg));
            }
        };
        let body = &bytes[..bytes.len().min(MAX_SEGMENT_RESPONSE_BYTES)];
        if !(200..300).contains(&status) {
            let snippet = String::from_utf8_lossy(&body[..body.len().min(160)])
                .trim()
                .to_owned();
            let msg = format!("TODB HTTP {status}: {snippet}");
            let _ = self
                .record_circuit_failure(SOURCE_TODB, status as i64, &msg, retry_after, now)
                .await;
            return Err(HexError::Upstream {
                code: status as i64,
                message: msg,
            });
        }
        let _ = self.record_circuit_success(SOURCE_TODB, now).await;
        let json_val: Value = serde_json::from_slice(body)
            .map_err(|e| HexError::Parse(format!("todb json parse error: {e}")))?;
        Ok(parse_external_segments_resolved(
            &json_val,
            &meta.item_id,
            SOURCE_TODB,
            meta.run_time_ms,
        ))
    }

    // -------------------------------------------------------------------------
    // Persistent Tiered Circuit Breaker (`segment_source_circuit_state`)
    // -------------------------------------------------------------------------

    pub async fn allow_source(&self, source: &str, now: DateTime<Utc>) -> bool {
        let src = source.trim().to_ascii_lowercase();
        if let Some(mem) = self.circuits.get(&src)
            && mem.open_until.is_some_and(|u| Instant::now() < u)
        {
            return false;
        }
        if let Ok(Some(st)) = self.store.get_segment_circuit_state(&src).await
            && let Some(ref open_str) = st.open_until
            && let Some(open_dt) = parse_compat_timestamp(open_str)
            && open_dt > now
        {
            return false;
        }
        true
    }

    pub async fn record_circuit_success(&self, source: &str, now: DateTime<Utc>) -> Result<()> {
        let src = source.trim().to_ascii_lowercase();
        if src.is_empty() {
            return Ok(());
        }
        self.circuits
            .insert(src.clone(), CircuitState { open_until: None });
        if let Ok(Some(prev)) = self.store.get_segment_circuit_state(&src).await
            && prev.consecutive_failures == 0
            && prev.open_until.is_none()
            && prev.category.is_empty()
            && prev.last_status_code == 200
            && let Some(ref last_ok) = prev.last_success_at
            && let Some(last_dt) = parse_compat_timestamp(last_ok)
            && (now - last_dt).num_seconds() >= 0
            && (now - last_dt).num_seconds() < HEALTHY_SUCCESS_PERSIST_WINDOW_SECS
        {
            return Ok(());
        }
        self.store
            .record_segment_source_circuit_outcome_with_meta(&src, true, 1, 1, "", 200, "")
            .await?;
        Ok(())
    }

    pub async fn record_circuit_failure(
        &self,
        source: &str,
        status_code: i64,
        err_msg: &str,
        retry_after: Option<Duration>,
        now: DateTime<Utc>,
    ) -> Result<SegmentSourceCircuitStateRow> {
        let src = source.trim().to_ascii_lowercase();
        let prev = self.store.get_segment_circuit_state(&src).await?;
        let est_failures = prev
            .as_ref()
            .map_or(1, |p| p.consecutive_failures.max(0) + 1);

        let raw_category = classify_circuit_category(status_code);
        let (max_failures, cooldown_secs) = match raw_category {
            CIRCUIT_CATEGORY_AUTH => (1, AUTH_OPEN_WINDOW_SECS),
            CIRCUIT_CATEGORY_RATE_LIMIT => {
                let win = retry_after
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(RATE_LIMIT_DEFAULT_WINDOW_SECS)
                    .clamp(RATE_LIMIT_DEFAULT_WINDOW_SECS, RATE_LIMIT_MAX_WINDOW_SECS);
                (1, win)
            }
            _ => (
                TRANSIENT_FAILURE_THRESHOLD,
                transient_backoff_secs(est_failures),
            ),
        };

        // Preserve an active higher-severity category (auth/rate_limit) if an existing open window
        // is still active and this error is transient.
        let preserve_prev_category = raw_category == CIRCUIT_CATEGORY_TRANSIENT
            && prev.as_ref().is_some_and(|p| {
                !p.category.is_empty()
                    && p.open_until
                        .as_deref()
                        .and_then(parse_compat_timestamp)
                        .is_some_and(|dt| dt > now)
            });
        let category_arg = if preserve_prev_category {
            ""
        } else {
            raw_category
        };

        let row = self
            .store
            .record_segment_source_circuit_outcome_with_meta(
                &src,
                false,
                cooldown_secs,
                max_failures,
                category_arg,
                status_code,
                err_msg,
            )
            .await?;

        let mem_open = row
            .open_until
            .as_deref()
            .and_then(parse_compat_timestamp)
            .and_then(|dt| {
                let secs = (dt - Utc::now()).num_seconds();
                (secs > 0).then(|| Instant::now() + Duration::from_secs(secs as u64))
            });
        self.circuits.insert(
            src,
            CircuitState {
                open_until: mem_open,
            },
        );
        Ok(row)
    }

    pub async fn list_circuit_states(&self) -> Result<Vec<SegmentSourceCircuitStateRow>> {
        self.store.list_segment_circuit_states().await
    }

    pub async fn reset_circuit_persistent(&self, source: &str) -> Result<()> {
        let src = source.trim().to_ascii_lowercase();
        self.circuits.remove(&src);
        self.store.reset_segment_circuit_state(&src).await
    }

    // -------------------------------------------------------------------------
    // CRUD & Season Marks (Preserved Backward-Compat Public API)
    // -------------------------------------------------------------------------

    /// Save a manual segment. Strictly rejects `end_ms <= start_ms` (including `-1`!).
    pub async fn save_manual_segment(&self, row: &MediaSegmentRow) -> Result<()> {
        let mut normalized = row.clone();
        if !normalized.segment_type.trim().is_empty() {
            normalized.segment_type = normalize_segment_type(&normalized.segment_type);
        }
        if normalized.start_ms < 0 || normalized.end_ms <= normalized.start_ms {
            return Err(HexError::InvalidInput(
                "segment end_ms must exceed start_ms (open-ended -1 is forbidden)".into(),
            ));
        }
        self.store.upsert_media_segment(&normalized).await?;
        self.invalidate_item_cache(&normalized.item_id);
        self.notify_host_segments_saved(
            &normalized.item_id,
            normalized.tmdb_id,
            i32::try_from(normalized.season_number).ok(),
            i32::try_from(normalized.episode_number).ok(),
            std::slice::from_ref(&normalized),
        )
        .await;
        Ok(())
    }

    /// Replace all manual segment marks for an item and invalidate its L1 cache entry.
    pub async fn save_manual_marks(&self, item_id: &str, rows: &[MediaSegmentRow]) -> Result<()> {
        let id = item_id.trim();
        if id.is_empty() {
            return Err(HexError::InvalidInput("item_id is required".into()));
        }
        let mut normalized = Vec::with_capacity(rows.len());
        for row in rows {
            let mut r = row.clone();
            r.item_id = id.to_owned();
            if !r.segment_type.trim().is_empty() {
                r.segment_type = normalize_segment_type(&r.segment_type);
            }
            if r.start_ms < 0 || r.end_ms <= r.start_ms {
                return Err(HexError::InvalidInput(
                    "segment end_ms must exceed start_ms (open-ended -1 is forbidden)".into(),
                ));
            }
            normalized.push(r);
        }
        self.store
            .replace_item_media_segments(id, &normalized)
            .await?;
        self.invalidate_item_cache(id);
        let first = normalized.first();
        self.notify_host_segments_saved(
            id,
            first.map(|r| r.tmdb_id).unwrap_or(0),
            first.and_then(|r| i32::try_from(r.season_number).ok()),
            first.and_then(|r| i32::try_from(r.episode_number).ok()),
            &normalized,
        )
        .await;
        Ok(())
    }

    pub async fn list_segments(&self, limit: i64) -> Result<Vec<MediaSegmentRow>> {
        sqlx::query_as("SELECT * FROM media_segments ORDER BY updated_at DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn status(&self) -> Result<SegmentStatusSummary> {
        let (total_segments,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_segments")
            .fetch_one(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        let (total_season_marks,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM media_season_intro_marks")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let now_inst = Instant::now();
        let now_utc = Utc::now();
        let mut open_set: HashSet<String> = self
            .circuits
            .iter()
            .filter(|e| e.value().open_until.is_some_and(|u| now_inst < u))
            .map(|e| e.key().clone())
            .collect();
        if let Ok(db_states) = self.store.list_segment_circuit_states().await {
            for st in db_states {
                if let Some(ref open_str) = st.open_until
                    && parse_compat_timestamp(open_str).is_some_and(|dt| dt > now_utc)
                {
                    open_set.insert(st.source);
                }
            }
        }
        let mut open_circuits: Vec<String> = open_set.into_iter().collect();
        open_circuits.sort();
        Ok(SegmentStatusSummary {
            total_segments,
            total_season_marks,
            open_circuits,
        })
    }

    pub fn reset_circuit(&self, source: &str) {
        let src = source.trim().to_ascii_lowercase();
        self.circuits.remove(&src);
        let store = self.store.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = store.reset_segment_circuit_state(&src).await;
            });
        }
    }

    /// Perform a safe manual recheck for an item:
    /// 1. Refreshes episode/series metadata from Emby (when configured) to repair stale IDs.
    /// 2. Queries IntroDB / TheIntroDB upstream FIRST without deleting existing DB rows.
    /// 3. Replaces existing DB rows ONLY AFTER upstream fetch succeeds cleanly — if upstream
    ///    times out, errors, or is circuit-broken, all existing DB rows are preserved intact!
    pub async fn manual_recheck(&self, meta: &SegmentItemMeta) -> Result<BackfillRunOutcome> {
        let item_id = meta.item_id.trim();
        if item_id.is_empty() {
            return Err(HexError::InvalidInput("item_id is required".into()));
        }
        let mut effective = meta.clone();
        if let Some(detail) = self.load_host_item_meta(item_id).await {
            if !detail.item_type.is_empty() {
                effective.item_type = detail.item_type;
            }
            if !detail.series_id.is_empty() {
                effective.series_id = detail.series_id;
            }
            if !detail.series_name.is_empty() {
                effective.series_name = detail.series_name;
            }
            if !detail.episode_name.is_empty() {
                effective.episode_name = detail.episode_name;
            }
            if !detail.imdb_id.is_empty() {
                effective.imdb_id = normalize_imdb_id(&detail.imdb_id);
            }
            if detail.tmdb_id > 0 {
                effective.tmdb_id = detail.tmdb_id;
            }
            if detail.season_number > 0 {
                effective.season_number = detail.season_number;
            }
            if detail.episode_number > 0 {
                effective.episode_number = detail.episode_number;
            }
            if detail.run_time_ms > 0 {
                effective.run_time_ms = detail.run_time_ms;
            }
            effective.series_key = effective.canonical_series_key();
        } else if let Some(emby) = self.emby_client()
            && let Ok(Some(detail)) = emby.item_detail_metadata(item_id).await
        {
            if !detail.item_type.is_empty() {
                effective.item_type = detail.item_type;
            }
            if !detail.series_id.is_empty() {
                effective.series_id = detail.series_id;
            }
            if !detail.series_name.is_empty() {
                effective.series_name = detail.series_name;
            }
            if !detail.name.is_empty() {
                effective.episode_name = detail.name;
            }
            if !detail.imdb_id.is_empty() {
                effective.imdb_id = normalize_imdb_id(&detail.imdb_id);
            }
            if detail.tmdb_id > 0 {
                effective.tmdb_id = detail.tmdb_id;
            }
            if detail.tvdb_id > 0 {
                effective.tvdb_id = detail.tvdb_id;
            }
            if detail.season_number > 0 {
                effective.season_number = detail.season_number;
            }
            if detail.episode_number > 0 {
                effective.episode_number = detail.episode_number;
            }
            if detail.run_time_ms > 0 {
                effective.run_time_ms = detail.run_time_ms;
            }
            effective.series_key = effective.canonical_series_key();
        }

        if !effective.can_fetch_external() {
            return Err(HexError::InvalidInput(
                "insufficient external ids (imdb/tmdb/tvdb + season/episode) for manual recheck"
                    .into(),
            ));
        }

        // Query upstream FIRST — NEVER delete/clear existing rows beforehand!
        let fetch_res = self.fetch_episode_segments(&effective).await;
        if let Some(err_msg) = fetch_res.transient_error {
            return Err(HexError::Upstream {
                code: 502,
                message: format!(
                    "upstream segment recheck failed (existing rows preserved): {err_msg}"
                ),
            });
        }
        if fetch_res.segments.is_empty() && fetch_res.tried_sources.is_empty() {
            return Err(HexError::Upstream {
                code: 503,
                message: "no segment source available for recheck (disabled or circuit open; existing rows preserved)".into(),
            });
        }

        // Only replace DB rows if upstream returned segments, OR if upstream cleanly returned 404
        // and there are no existing valid `ok` rows to accidentally destroy.
        if !fetch_res.segments.is_empty() {
            let (saved, wrote_missing) = self.persist_fetch_result(&effective, &fetch_res).await?;
            return Ok(BackfillRunOutcome {
                item_id: item_id.to_owned(),
                status: if saved { "done" } else { "unchanged" }.into(),
                saved_segments: fetch_res.segments.len(),
                wrote_missing,
                error: String::new(),
            });
        }

        let existing = self.store.get_media_segments(item_id).await?;
        let has_existing_ok = existing
            .iter()
            .any(|r| r.status == STATUS_OK && r.end_ms > r.start_ms);
        if has_existing_ok {
            return Ok(BackfillRunOutcome {
                item_id: item_id.to_owned(),
                status: "preserved".into(),
                saved_segments: 0,
                wrote_missing: false,
                error: String::new(),
            });
        }

        // No valid ok rows existed (e.g. only anomaly/missing/empty); atomically replace with fresh missing row.
        let now_iso = Utc::now().to_rfc3339();
        let sentinel = MediaSegmentRow {
            id: 0,
            item_id: item_id.to_owned(),
            segment_type: TYPE_INTRO.to_owned(),
            series_id: effective.series_id.clone(),
            series_key: effective.canonical_series_key(),
            series_name: effective.series_name.clone(),
            episode_name: effective.episode_name.clone(),
            imdb_id: normalize_imdb_id(&effective.imdb_id),
            tmdb_id: effective.tmdb_id,
            season_number: effective.season_number,
            episode_number: effective.episode_number,
            start_ms: 0,
            end_ms: 0,
            source: "none".into(),
            confidence: 0.0,
            status: STATUS_MISSING.to_owned(),
            anomaly_reason: String::new(),
            checked_at: now_iso.clone(),
            created_at: now_iso.clone(),
            updated_at: now_iso,
        };
        self.store
            .replace_item_media_segments(item_id, &[sentinel])
            .await?;
        self.invalidate_item_cache(item_id);
        Ok(BackfillRunOutcome {
            item_id: item_id.to_owned(),
            status: "done".into(),
            saved_segments: 0,
            wrote_missing: true,
            error: String::new(),
        })
    }

    pub async fn clear_item_segments(&self, item_id: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM media_segments WHERE item_id = ?")
            .bind(item_id)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        self.invalidate_item_cache(item_id);
        Ok(res.rows_affected())
    }

    pub async fn delete_item_segments(&self, item_id: &str) -> Result<u64> {
        self.clear_item_segments(item_id).await
    }

    pub async fn list_season_intro_marks(&self) -> Result<Vec<SeasonIntroMarkRow>> {
        sqlx::query_as(
            "SELECT * FROM media_season_intro_marks ORDER BY series_key ASC, season_number ASC, from_episode ASC",
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn upsert_season_intro_mark(&self, mark: &SeasonIntroMarkRow) -> Result<i64> {
        if mark.intro_end_ms <= mark.intro_start_ms {
            return Err(HexError::InvalidInput(
                "intro_end_ms must exceed intro_start_ms".into(),
            ));
        }
        let now = Utc::now().to_rfc3339();
        let (id,): (i64,) = sqlx::query_as(
            r#"INSERT INTO media_season_intro_marks
               (series_key, series_name, tmdb_id, season_number, from_episode, intro_start_ms, intro_end_ms, note, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(series_key, season_number, from_episode) DO UPDATE SET
                 series_name = excluded.series_name,
                 tmdb_id = excluded.tmdb_id,
                 intro_start_ms = excluded.intro_start_ms,
                 intro_end_ms = excluded.intro_end_ms,
                 note = excluded.note,
                 updated_at = excluded.updated_at
               RETURNING id"#,
        )
        .bind(&mark.series_key)
        .bind(&mark.series_name)
        .bind(mark.tmdb_id)
        .bind(mark.season_number)
        .bind(mark.from_episode.max(1))
        .bind(mark.intro_start_ms)
        .bind(mark.intro_end_ms)
        .bind(&mark.note)
        .bind(&now)
        .bind(&now)
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        self.invalidate_season_intro_marks_cache();
        self.clear_segment_cache();
        Ok(id)
    }

    pub async fn delete_season_intro_mark(&self, id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM media_season_intro_marks WHERE id = ?")
            .bind(id)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        self.invalidate_season_intro_marks_cache();
        self.clear_segment_cache();
        Ok(res.rows_affected())
    }

    async fn find_season_intro_mark(
        &self,
        series_keys: &[String],
        tmdb_id: i64,
        season_number: i64,
        episode_number: i64,
    ) -> Result<Option<(i64, i64)>> {
        let mark = self
            .match_season_intro_mark_cached(series_keys, tmdb_id, season_number, episode_number)
            .await?;
        Ok(mark.map(|m| (m.intro_start_ms, m.intro_end_ms)))
    }
}

/// Background worker consuming Stage 1B `segment_backfill_queue`.
#[derive(Clone)]
pub struct MediaSegmentBackfillWorker {
    service: MediaSegmentsService,
}

impl MediaSegmentBackfillWorker {
    pub fn new(service: MediaSegmentsService) -> Self {
        Self { service }
    }

    pub async fn enqueue(
        &self,
        meta: &SegmentItemMeta,
        reason: &str,
        priority: i64,
        force_reset: bool,
    ) -> Result<()> {
        let now_iso = Utc::now().to_rfc3339();
        let row = SegmentBackfillQueueRow {
            item_id: meta.item_id.clone(),
            series_id: meta.series_id.clone(),
            series_key: meta.canonical_series_key(),
            series_name: meta.series_name.clone(),
            episode_name: meta.episode_name.clone(),
            imdb_id: normalize_imdb_id(&meta.imdb_id),
            tmdb_id: meta.tmdb_id,
            season_number: meta.season_number,
            episode_number: meta.episode_number,
            reason: reason.to_owned(),
            priority,
            status: "pending".into(),
            attempts: 0,
            next_retry_at: now_iso.clone(),
            last_error: String::new(),
            created_at: now_iso.clone(),
            updated_at: now_iso,
        };
        self.service
            .store()
            .enqueue_segment_backfill(&row, force_reset)
            .await
    }

    pub async fn recover_stale(&self, older_than_secs: i64) -> Result<u64> {
        self.service
            .store()
            .recover_stale_segment_backfill(older_than_secs)
            .await
    }

    /// Claim and process a single job from `segment_backfill_queue`.
    pub async fn process_one(&self) -> Result<Option<BackfillRunOutcome>> {
        let Some(job) = self.service.store().claim_next_segment_backfill().await? else {
            return Ok(None);
        };
        let parsed_tvdb = job
            .series_key
            .trim()
            .strip_prefix("tvdb:")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let mut meta = SegmentItemMeta {
            item_id: job.item_id.clone(),
            item_type: "Episode".into(),
            series_id: job.series_id.clone(),
            series_key: job.series_key.clone(),
            series_name: job.series_name.clone(),
            episode_name: job.episode_name.clone(),
            imdb_id: job.imdb_id.clone(),
            tmdb_id: job.tmdb_id,
            tvdb_id: parsed_tvdb,
            season_number: job.season_number,
            episode_number: job.episode_number,
            run_time_ms: 0,
        };

        // Enrich missing external IDs or runtime from Emby when configured; whenever the item
        // belongs to a parent Series (or on `manual_recheck`), unconditionally overwrite
        // episode-level IMDb/TMDB/TVDB IDs with parent Series IDs regardless of enqueue reason.
        let is_manual_recheck = job.reason.eq_ignore_ascii_case("manual_recheck");
        if is_manual_recheck
            || !meta.series_id.is_empty()
            || !meta.can_fetch_external()
            || meta.series_name.is_empty()
            || meta.run_time_ms <= 0
            || meta.tvdb_id <= 0
        {
            if let Some(detail) = self.service.load_host_item_meta(&meta.item_id).await {
                let prefer_series_ids =
                    is_manual_recheck || !meta.series_id.is_empty() || !detail.series_id.is_empty();
                if prefer_series_ids {
                    if !detail.imdb_id.is_empty() {
                        meta.imdb_id = normalize_imdb_id(&detail.imdb_id);
                    }
                    if detail.tmdb_id > 0 {
                        meta.tmdb_id = detail.tmdb_id;
                    }
                } else {
                    if meta.imdb_id.is_empty() && !detail.imdb_id.is_empty() {
                        meta.imdb_id = normalize_imdb_id(&detail.imdb_id);
                    }
                    if meta.tmdb_id <= 0 {
                        meta.tmdb_id = detail.tmdb_id;
                    }
                }
                if (is_manual_recheck || meta.season_number <= 0) && detail.season_number > 0 {
                    meta.season_number = detail.season_number;
                }
                if (is_manual_recheck || meta.episode_number <= 0) && detail.episode_number > 0 {
                    meta.episode_number = detail.episode_number;
                }
                if (is_manual_recheck || meta.run_time_ms <= 0) && detail.run_time_ms > 0 {
                    meta.run_time_ms = detail.run_time_ms;
                }
                if (is_manual_recheck || meta.series_id.is_empty()) && !detail.series_id.is_empty()
                {
                    meta.series_id = detail.series_id;
                }
                if (is_manual_recheck || meta.series_name.is_empty())
                    && !detail.series_name.is_empty()
                {
                    meta.series_name = detail.series_name;
                }
                if (is_manual_recheck || meta.episode_name.is_empty())
                    && !detail.episode_name.is_empty()
                {
                    meta.episode_name = detail.episode_name;
                }
                if prefer_series_ids {
                    meta.series_key = meta.canonical_series_key();
                }
            } else if let Some(emby) = self.service.emby_client()
                && let Ok(Some(detail)) = emby.item_detail_metadata(&meta.item_id).await
            {
                let prefer_series_ids =
                    is_manual_recheck || !meta.series_id.is_empty() || !detail.series_id.is_empty();
                if prefer_series_ids {
                    if !detail.imdb_id.is_empty() {
                        meta.imdb_id = normalize_imdb_id(&detail.imdb_id);
                    }
                    if detail.tmdb_id > 0 {
                        meta.tmdb_id = detail.tmdb_id;
                    }
                    if detail.tvdb_id > 0 {
                        meta.tvdb_id = detail.tvdb_id;
                    }
                } else {
                    if meta.imdb_id.is_empty() && !detail.imdb_id.is_empty() {
                        meta.imdb_id = normalize_imdb_id(&detail.imdb_id);
                    }
                    if meta.tmdb_id <= 0 {
                        meta.tmdb_id = detail.tmdb_id;
                    }
                    if meta.tvdb_id <= 0 {
                        meta.tvdb_id = detail.tvdb_id;
                    }
                }

                if is_manual_recheck {
                    if detail.season_number > 0 {
                        meta.season_number = detail.season_number;
                    }
                    if detail.episode_number > 0 {
                        meta.episode_number = detail.episode_number;
                    }
                    if detail.run_time_ms > 0 {
                        meta.run_time_ms = detail.run_time_ms;
                    }
                    if !detail.series_id.is_empty() {
                        meta.series_id = detail.series_id;
                    }
                    if !detail.series_name.is_empty() {
                        meta.series_name = detail.series_name;
                    }
                    if !detail.name.is_empty() {
                        meta.episode_name = detail.name;
                    }
                } else {
                    if meta.season_number <= 0 {
                        meta.season_number = detail.season_number;
                    }
                    if meta.episode_number <= 0 {
                        meta.episode_number = detail.episode_number;
                    }
                    if meta.run_time_ms <= 0 {
                        meta.run_time_ms = detail.run_time_ms;
                    }
                    if meta.series_id.is_empty() {
                        meta.series_id = detail.series_id;
                    }
                    if meta.series_name.is_empty() {
                        meta.series_name = detail.series_name;
                    }
                    if meta.episode_name.is_empty() {
                        meta.episode_name = detail.name;
                    }
                }

                if prefer_series_ids {
                    meta.series_key = meta.canonical_series_key();
                }
            }
        }

        if !meta.can_fetch_external() {
            self.service
                .store()
                .complete_segment_backfill(&job.item_id, "done", "insufficient external ids", None)
                .await?;
            return Ok(Some(BackfillRunOutcome {
                item_id: job.item_id,
                status: "done".into(),
                saved_segments: 0,
                wrote_missing: false,
                error: "insufficient external ids".into(),
            }));
        }

        let res = self.service.fetch_episode_segments(&meta).await;
        let (saved, wrote_missing) = self.service.persist_fetch_result(&meta, &res).await?;

        if saved || wrote_missing {
            self.service
                .store()
                .complete_segment_backfill(&job.item_id, "done", "", None)
                .await?;
            return Ok(Some(BackfillRunOutcome {
                item_id: job.item_id,
                status: "done".into(),
                saved_segments: res.segments.len(),
                wrote_missing,
                error: String::new(),
            }));
        }

        // Transient error or all sources skipped due to open circuits -> quadratic backoff retry.
        let err_msg = res
            .transient_error
            .unwrap_or_else(|| "all segment sources skipped (circuit open)".into());
        let backoff_secs = (120i64 * job.attempts.max(1) * job.attempts.max(1)).min(6 * 3600);
        let next_retry = (Utc::now() + ChronoDuration::seconds(backoff_secs)).to_rfc3339();
        let next_status = if job.attempts >= BACKFILL_MAX_ATTEMPTS {
            "failed"
        } else {
            "pending"
        };
        self.service
            .store()
            .complete_segment_backfill(&job.item_id, next_status, &err_msg, Some(&next_retry))
            .await?;

        Ok(Some(BackfillRunOutcome {
            item_id: job.item_id,
            status: next_status.into(),
            saved_segments: 0,
            wrote_missing: false,
            error: err_msg,
        }))
    }

    pub async fn drain_once(&self, max_jobs: usize) -> Result<Vec<BackfillRunOutcome>> {
        let mut outcomes = Vec::new();
        for _ in 0..max_jobs.max(1) {
            match self.process_one().await? {
                Some(o) => outcomes.push(o),
                None => break,
            }
        }
        Ok(outcomes)
    }
}

// =============================================================================
// Chapter Injection & Validation Helpers (Go Parity)
// =============================================================================

/// Inject `IntroStart` / `IntroEnd` / `CreditsStart` into a single Emby `BaseItemDto` JSON object's
/// `Chapters` array. Manual segments overwrite existing markers; automatic sources only fill missing
/// markers. Strips any `null` elements, stably sorts by `StartPositionTicks`, and re-indexes `ChapterIndex`.
pub fn inject_emby_chapters(item_json: &mut Value, segments: &[ResolvedSegment]) -> bool {
    let Some(obj) = item_json.as_object_mut() else {
        return false;
    };
    if !has_injectable_segments(segments) {
        return false;
    }
    let mut chapters: Vec<Map<String, Value>> = match obj.get("Chapters") {
        Some(Value::Array(arr)) => arr.iter().filter_map(|v| v.as_object().cloned()).collect(),
        _ => Vec::new(),
    };

    let has_marker = |list: &[Map<String, Value>], marker: &str| -> bool {
        list.iter().any(|ch| {
            ch.get("MarkerType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case(marker))
        })
    };
    let remove_marker = |list: &mut Vec<Map<String, Value>>, marker: &str| {
        list.retain(|ch| {
            !ch.get("MarkerType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case(marker))
        });
    };

    let mut changed = false;
    for seg in segments {
        if seg.status != STATUS_OK || seg.end_ms <= seg.start_ms {
            continue;
        }
        let is_manual = seg.source == SOURCE_MANUAL || seg.source == "manual_season";
        match seg.segment_type.as_str() {
            TYPE_INTRO => {
                if is_manual {
                    remove_marker(&mut chapters, "IntroStart");
                    remove_marker(&mut chapters, "IntroEnd");
                }
                if !has_marker(&chapters, "IntroStart") {
                    let mut m = Map::new();
                    m.insert(
                        "StartPositionTicks".into(),
                        json!(seg.start_ms * TICKS_PER_MILLISECOND),
                    );
                    m.insert("Name".into(), json!("Intro"));
                    m.insert("MarkerType".into(), json!("IntroStart"));
                    chapters.push(m);
                    changed = true;
                }
                if !has_marker(&chapters, "IntroEnd") {
                    let mut m = Map::new();
                    m.insert(
                        "StartPositionTicks".into(),
                        json!(seg.end_ms * TICKS_PER_MILLISECOND),
                    );
                    m.insert("Name".into(), json!("Intro End"));
                    m.insert("MarkerType".into(), json!("IntroEnd"));
                    chapters.push(m);
                    changed = true;
                }
            }
            TYPE_CREDITS => {
                if is_manual {
                    remove_marker(&mut chapters, "CreditsStart");
                }
                if !has_marker(&chapters, "CreditsStart") {
                    let mut m = Map::new();
                    m.insert(
                        "StartPositionTicks".into(),
                        json!(seg.start_ms * TICKS_PER_MILLISECOND),
                    );
                    m.insert("Name".into(), json!("Credits"));
                    m.insert("MarkerType".into(), json!("CreditsStart"));
                    chapters.push(m);
                    changed = true;
                }
            }
            _ => {}
        }
    }

    if !changed {
        return false;
    }

    chapters.sort_by_key(|ch| {
        ch.get("StartPositionTicks")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0)
    });
    for (idx, ch) in chapters.iter_mut().enumerate() {
        ch.insert("ChapterIndex".into(), json!(idx));
    }

    obj.insert(
        "Chapters".into(),
        Value::Array(chapters.into_iter().map(Value::Object).collect()),
    );
    true
}

/// Inject `Chapters` into an Emby `{"Items": [...]}` response (e.g. `/Items`, `/NextUp`, `/Resume`).
pub fn inject_emby_items_list_chapters<F>(list_json: &mut Value, mut resolve_fn: F) -> bool
where
    F: FnMut(&Value) -> Vec<ResolvedSegment>,
{
    let Some(items) = list_json.get_mut("Items").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut any_changed = false;
    for item in items.iter_mut() {
        let segs = resolve_fn(item);
        if inject_emby_chapters(item, &segs) {
            any_changed = true;
        }
    }
    any_changed
}

fn has_injectable_segments(segments: &[ResolvedSegment]) -> bool {
    segments.iter().any(|s| {
        s.status == STATUS_OK
            && s.end_ms > s.start_ms
            && matches!(s.segment_type.as_str(), TYPE_INTRO | TYPE_CREDITS)
    })
}

/// Validate segment boundaries matching Go `ValidateSegment`.
/// Rejects invalid types, negative start, `end_ms <= start_ms` (including `-1`),
/// duration < 2s or > 30m, and intro duration > 12m or start > 20m.
pub fn validate_segment(
    seg_type: &str,
    start_ms: i64,
    end_ms: i64,
) -> std::result::Result<(), String> {
    let norm = normalize_segment_type(seg_type);
    if norm.is_empty() {
        return Err("unsupported segment type".into());
    }
    if start_ms < 0 {
        return Err("negative start_ms".into());
    }
    if end_ms <= start_ms {
        return Err("end_ms <= start_ms".into());
    }
    let duration_ms = end_ms - start_ms;
    if duration_ms < 2_000 {
        return Err("segment shorter than 2s".into());
    }
    if duration_ms > 30 * 60 * 1_000 {
        return Err("segment longer than 30m".into());
    }
    if norm == TYPE_INTRO {
        if duration_ms > 12 * 60 * 1_000 {
            return Err("intro duration exceeds 12m".into());
        }
        if start_ms > 20 * 60 * 1_000 {
            return Err("intro starts after 20m".into());
        }
    }
    Ok(())
}

pub fn normalize_imdb_id(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    if s.starts_with("tt") && s.len() > 2 {
        s
    } else {
        String::new()
    }
}

pub fn normalize_segment_type(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "intro" | "opening" | "op" | "introstart" => TYPE_INTRO.to_owned(),
        "recap" | "previously" => TYPE_RECAP.to_owned(),
        "credits" | "outro" | "ending" | "ed" | "creditsstart" => TYPE_CREDITS.to_owned(),
        "preview" | "next_episode_preview" => TYPE_PREVIEW.to_owned(),
        _ => String::new(),
    }
}

pub fn to_emby_segment_type(seg_type: &str) -> &'static str {
    match normalize_segment_type(seg_type).as_str() {
        TYPE_INTRO => "Intro",
        TYPE_RECAP => "Recap",
        TYPE_CREDITS => "Outro",
        TYPE_PREVIEW => "Preview",
        _ => "Intro",
    }
}

fn classify_circuit_category(status_code: i64) -> &'static str {
    match status_code {
        401 | 403 => CIRCUIT_CATEGORY_AUTH,
        429 => CIRCUIT_CATEGORY_RATE_LIMIT,
        _ => CIRCUIT_CATEGORY_TRANSIENT,
    }
}

fn transient_backoff_secs(failures: i64) -> i64 {
    match failures {
        f if f <= 3 => 2 * 60,
        4 => 5 * 60,
        5 => 15 * 60,
        _ => 30 * 60,
    }
}

fn parse_retry_after(raw: &str, now: DateTime<Utc>) -> Option<Duration> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(secs) = s.parse::<u64>()
        && secs > 0
    {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        let diff = (dt.with_timezone(&Utc) - now).num_seconds();
        if diff > 0 {
            return Some(Duration::from_secs(diff as u64));
        }
    }
    None
}

fn build_todb_endpoint(base: &str, meta: &SegmentItemMeta) -> String {
    let base = base.trim().trim_end_matches('/');
    let lower = base.to_ascii_lowercase();
    let path = if lower.ends_with("/v4") || lower.ends_with("/v3") || lower.ends_with("/v2") {
        "/media"
    } else {
        "/v4/media"
    };
    let id_param = if meta.tvdb_id > 0 {
        format!("tvdbId={}", meta.tvdb_id)
    } else if meta.tmdb_id > 0 {
        format!("tmdbId={}", meta.tmdb_id)
    } else {
        format!(
            "imdbId={}",
            urlencoding::encode(&normalize_imdb_id(&meta.imdb_id))
        )
    };
    format!(
        "{base}{path}?{id_param}&season={}&episode={}",
        meta.season_number, meta.episode_number
    )
}

fn build_segment_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut b = reqwest::Client::builder().timeout(Duration::from_secs(10));
    if let Some(p) = proxy_url.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(proxy) = reqwest::Proxy::all(p)
    {
        b = b.proxy(proxy);
    }
    b.build().unwrap_or_default()
}

fn extract_segment_range_normalized(
    obj: &Value,
    seg_type: &str,
    allow_null_start: bool,
    allow_null_end_for_credits: bool,
    run_time_ms: i64,
) -> Option<(i64, i64, f64)> {
    let norm = normalize_segment_type(seg_type);
    if norm.is_empty() {
        return None;
    }

    let parse_num = |v: &Value| -> Option<f64> {
        if let Some(f) = v.as_f64() {
            Some(f)
        } else if let Some(i) = v.as_i64() {
            Some(i as f64)
        } else if let Some(s) = v.as_str() {
            s.trim().parse::<f64>().ok()
        } else {
            None
        }
    };

    let resolve_pair = |start_key: &str, end_key: &str, scale: f64| -> Option<(i64, i64)> {
        let s_present = obj.get(start_key).is_some();
        let e_present = obj.get(end_key).is_some();
        if !s_present && !e_present {
            return None;
        }
        let s_val = obj.get(start_key).and_then(parse_num);
        let e_val = obj.get(end_key).and_then(parse_num);
        match (s_val, e_val) {
            (Some(s), Some(e)) => {
                let s_ms = (s * scale).round() as i64;
                let e_ms = (e * scale).round() as i64;
                (s_ms >= 0 && e_ms > s_ms).then_some((s_ms, e_ms))
            }
            (None, Some(e)) if s_present && allow_null_start => {
                let e_ms = (e * scale).round() as i64;
                (e_ms > 0).then_some((0, e_ms))
            }
            (Some(s), None) if e_present && allow_null_end_for_credits && norm == TYPE_CREDITS => {
                let s_ms = (s * scale).round() as i64;
                if s_ms < 0 {
                    return None;
                }
                // P0-09: Normalize open-ended credits to run_time_ms or start + 60s — NEVER -1!
                let e_ms = if run_time_ms > s_ms {
                    run_time_ms
                } else {
                    s_ms + SYNTHETIC_CREDITS_DURATION_MS
                };
                Some((s_ms, e_ms))
            }
            _ => None,
        }
    };

    let (start_ms, end_ms) = resolve_pair("start_ms", "end_ms", 1.0)
        .or_else(|| {
            let st = obj.get("StartTicks").and_then(parse_num)?;
            let et = obj.get("EndTicks").and_then(parse_num)?;
            let s = (st as i64) / TICKS_PER_MILLISECOND;
            let e = (et as i64) / TICKS_PER_MILLISECOND;
            (s >= 0 && e > s).then_some((s, e))
        })
        .or_else(|| resolve_pair("start_sec", "end_sec", 1000.0))
        .or_else(|| resolve_pair("start_seconds", "end_seconds", 1000.0))
        .or_else(|| resolve_pair("start", "end", 1000.0))?;

    let confidence = obj.get("confidence").and_then(parse_num).unwrap_or(0.9);
    Some((start_ms, end_ms, confidence))
}

fn parse_external_segments_resolved(
    body: &Value,
    item_id: &str,
    source: &str,
    run_time_ms: i64,
) -> Vec<ResolvedSegment> {
    let raw = parse_segments_internal(body, true, true, run_time_ms);
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (seg_type, start_ms, end_ms, confidence) in raw {
        if !seen.insert(seg_type.clone()) {
            continue;
        }
        let (status, anomaly_reason) = match validate_segment(&seg_type, start_ms, end_ms) {
            Ok(()) => (STATUS_OK.to_owned(), String::new()),
            Err(reason) => (STATUS_ANOMALY.to_owned(), reason),
        };
        out.push(ResolvedSegment {
            item_id: item_id.to_owned(),
            segment_type: seg_type,
            start_ms,
            end_ms,
            source: source.to_owned(),
            confidence,
            status,
            anomaly_reason,
        });
    }
    out
}

fn parse_segments_internal(
    body: &Value,
    allow_null_start: bool,
    allow_null_end_for_credits: bool,
    run_time_ms: i64,
) -> Vec<(String, i64, i64, f64)> {
    let mut out = Vec::new();
    let mut push_one = |seg_type: &str, obj: &Value| {
        let norm = normalize_segment_type(seg_type);
        if !norm.is_empty()
            && let Some((s, e, c)) = extract_segment_range_normalized(
                obj,
                &norm,
                allow_null_start,
                allow_null_end_for_credits,
                run_time_ms,
            )
        {
            out.push((norm, s, e, c));
        }
    };

    for key in ["intro", "recap", "credits", "outro", "preview"] {
        if let Some(val) = body.get(key) {
            if let Some(arr) = val.as_array() {
                for item in arr {
                    push_one(key, item);
                }
            } else if val.is_object() {
                push_one(key, val);
            }
        }
    }

    for key in ["segments", "items", "Items"] {
        if let Some(arr) = body.get(key).and_then(Value::as_array) {
            for item in arr {
                let kind = item
                    .get("type")
                    .or_else(|| item.get("Type"))
                    .or_else(|| item.get("segment_type"))
                    .or_else(|| item.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("intro");
                push_one(kind, item);
            }
        }
    }

    if out.is_empty() {
        let top_kind = body
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !normalize_segment_type(s).is_empty())
            .unwrap_or("intro");
        if let Some((s, e, c)) = extract_segment_range_normalized(
            body,
            top_kind,
            allow_null_start,
            allow_null_end_for_credits,
            run_time_ms,
        ) {
            out.push((normalize_segment_type(top_kind), s, e, c));
        }
    }

    out
}

/// Parse IntroDB `/segments` (or legacy `/intro`) JSON into `(segment_type, start_ms, end_ms, confidence)`.
pub fn parse_introdb_segments(body: &Value) -> Vec<(String, i64, i64, f64)> {
    parse_segments_internal(body, false, false, 0)
}

/// Parse TheIntroDB v4 `/v4/media` JSON into `(segment_type, start_ms, end_ms, confidence)`.
/// Maps `start_ms: null -> 0` and normalizes open-ended `credits`/`outro` (`end_ms: null`)
/// to `run_time_ms` (if provided and `> start_ms`) or `start_ms + 60_000` (NEVER `-1`).
pub fn parse_theintrodb_v4_segments(body: &Value) -> Vec<(String, i64, i64, f64)> {
    parse_theintrodb_v4_segments_with_runtime(body, 0)
}

pub fn parse_theintrodb_v4_segments_with_runtime(
    body: &Value,
    run_time_ms: i64,
) -> Vec<(String, i64, i64, f64)> {
    parse_segments_internal(body, true, true, run_time_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_introdb_multi_segment_payload() {
        let body = json!({
            "intro": { "start_sec": 12.5, "end_sec": 95.0, "confidence": 0.95 },
            "recap": { "start_sec": 0.0, "end_sec": 12.0 },
            "outro": { "start_ms": 2400000, "end_ms": 2520000 }
        });
        let segs = parse_introdb_segments(&body);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].0, "intro");
        assert_eq!((segs[0].1, segs[0].2), (12500, 95000));
        assert_eq!(segs[1].0, "recap");
        assert_eq!(segs[2].0, "credits");
        assert_eq!((segs[2].1, segs[2].2), (2400000, 2520000));
    }

    #[test]
    fn parses_theintrodb_v4_normalizing_open_ended_credits_never_negative_one() {
        let body = json!({
            "intro": [{ "start_ms": null, "end_ms": 88000, "confidence": 0.88 }],
            "credits": [{ "start_ms": 2500000, "end_ms": null }]
        });
        let segs = parse_theintrodb_v4_segments(&body);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].0, "intro");
        assert_eq!((segs[0].1, segs[0].2), (0, 88000));
        assert_eq!(segs[1].0, "credits");
        assert_eq!(
            (segs[1].1, segs[1].2),
            (2500000, 2500000 + SYNTHETIC_CREDITS_DURATION_MS)
        );

        let with_rt = parse_theintrodb_v4_segments_with_runtime(&body, 2680000);
        assert_eq!((with_rt[1].1, with_rt[1].2), (2500000, 2680000));
    }

    #[test]
    fn validates_segments_and_injects_chapters_cleanly() {
        assert!(validate_segment("intro", 5_000, 95_000).is_ok());
        assert!(validate_segment("credits", 2_500_000, -1).is_err());
        assert!(validate_segment("intro", 0, 1_000).is_err()); // < 2s
        assert!(validate_segment("intro", 25 * 60 * 1000, 26 * 60 * 1000).is_err()); // starts > 20m

        let mut item = json!({
            "Id": "ep-1",
            "Chapters": [
                null,
                { "StartPositionTicks": 500_000_000_i64, "Name": "Scene 1" }
            ]
        });
        let segs = vec![
            ResolvedSegment {
                item_id: "ep-1".into(),
                segment_type: "intro".into(),
                start_ms: 10_000,
                end_ms: 90_000,
                source: "manual".into(),
                confidence: 1.0,
                status: "ok".into(),
                anomaly_reason: String::new(),
            },
            ResolvedSegment {
                item_id: "ep-1".into(),
                segment_type: "credits".into(),
                start_ms: 2_400_000,
                end_ms: 2_460_000,
                source: "todb".into(),
                confidence: 0.9,
                status: "ok".into(),
                anomaly_reason: String::new(),
            },
        ];
        assert!(inject_emby_chapters(&mut item, &segs));
        let chapters = item["Chapters"].as_array().unwrap();
        assert_eq!(chapters.len(), 4); // Scene 1 + IntroStart + IntroEnd + CreditsStart (null stripped)
        assert_eq!(chapters[0]["MarkerType"], "IntroStart");
        assert_eq!(chapters[0]["StartPositionTicks"], 100_000_000);
        assert_eq!(chapters[0]["ChapterIndex"], 0);
        assert_eq!(chapters[1]["Name"], "Scene 1");
        assert_eq!(chapters[1]["ChapterIndex"], 1);
        assert_eq!(chapters[2]["MarkerType"], "IntroEnd");
        assert_eq!(chapters[2]["StartPositionTicks"], 900_000_000);
        assert_eq!(chapters[3]["MarkerType"], "CreditsStart");
        assert_eq!(chapters[3]["StartPositionTicks"], 24_000_000_000_i64);
    }

    #[tokio::test]
    async fn d1_p1_6_unconditionally_prefers_parent_series_ids_for_episodes() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let introdb_queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let queries_srv = introdb_queries.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let queries = queries_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("").to_owned();
                    let body = if first_line.contains("Ids=series-100") {
                        json!({
                            "Items": [{
                                "Id": "series-100",
                                "Type": "Series",
                                "Name": "Parent Show",
                                "ProviderIds": { "Imdb": "tt1111111", "Tmdb": "11111", "Tvdb": "77777" }
                            }]
                        })
                        .to_string()
                    } else if first_line.contains("Ids=ep-1") || first_line.contains("Ids=ep-2") {
                        let ep_id = if first_line.contains("Ids=ep-2") {
                            "ep-2"
                        } else {
                            "ep-1"
                        };
                        json!({
                            "Items": [{
                                "Id": ep_id,
                                "Type": "Episode",
                                "Name": "Pilot",
                                "SeriesId": "series-100",
                                "SeriesName": "Parent Show",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "RunTimeTicks": 30_000_000_000_i64,
                                "ProviderIds": { "Imdb": "tt9999999", "Tmdb": "99999", "Tvdb": "88888" }
                            }]
                        })
                        .to_string()
                    } else if first_line.contains("/segments") || first_line.contains("/intro") {
                        queries.lock().unwrap().push(first_line.clone());
                        json!({
                            "intro": { "start_sec": 10.0, "end_sec": 90.0, "confidence": 0.95 }
                        })
                        .to_string()
                    } else {
                        "{}".to_owned()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let base_url = format!("http://{addr}");
        let svc = MediaSegmentsService::new(db.store())
            .with_emby_config(EmbyConfig {
                url: base_url.clone(),
                api_key: "emby-key".into(),
                ..Default::default()
            })
            .with_config(
                MediaSegmentsConfig {
                    enabled: true,
                    introdb_enabled: true,
                    introdb_base_url: base_url,
                    todb_enabled: false,
                    ..Default::default()
                },
                None,
            );

        // 1. `resolve_episode_external_ids` must overwrite episode-level IDs with parent Series IDs
        let mut ep_pids = HashMap::new();
        ep_pids.insert("Imdb".into(), "tt9999999".into());
        ep_pids.insert("Tmdb".into(), "99999".into());
        ep_pids.insert("Tvdb".into(), "88888".into());
        let resolved = svc
            .resolve_episode_external_ids(&EmbyItemDetail {
                id: "ep-1".into(),
                series_id: "series-100".into(),
                provider_ids: ep_pids,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(resolved.from_parent_series);
        assert_eq!(resolved.imdb_id, "tt1111111");
        assert_eq!(resolved.tmdb_id, 11111);
        assert_eq!(resolved.tvdb_id, 77777);

        // 2. `MediaSegmentBackfillWorker::process_one` must override episode IDs for BOTH
        //    `webhook_library_new` and `webhook_playback` (not only `manual_recheck`)
        let worker = MediaSegmentBackfillWorker::new(svc.clone());
        for (ep_id, reason) in [
            ("ep-1", "webhook_library_new"),
            ("ep-2", "webhook_playback"),
        ] {
            worker
                .enqueue(
                    &SegmentItemMeta {
                        item_id: ep_id.into(),
                        item_type: "Episode".into(),
                        series_id: "series-100".into(),
                        series_key: "tmdb:99999".into(),
                        series_name: "Parent Show".into(),
                        episode_name: "Pilot".into(),
                        imdb_id: "tt9999999".into(),
                        tmdb_id: 99999,
                        tvdb_id: 88888,
                        season_number: 1,
                        episode_number: 1,
                        run_time_ms: 0,
                    },
                    reason,
                    10,
                    true,
                )
                .await
                .unwrap();
            let outcome = worker.process_one().await.unwrap().expect("job processed");
            assert_eq!(outcome.status, "done");
            assert!(outcome.saved_segments >= 1);
        }

        let recorded = introdb_queries.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        for q in &recorded {
            assert!(
                q.contains("tt1111111"),
                "expected parent Series IMDb ID tt1111111 in query: {q}"
            );
            assert!(
                !q.contains("tt9999999"),
                "episode-level IMDb ID tt9999999 must be overwritten: {q}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn d1_p2_1_expired_missing_negative_cache_triggers_recheck_while_fresh_and_anomaly_suppress()
     {
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let store = db.store();
        let svc = MediaSegmentsService::new(store.clone());

        let now = Utc::now();
        let expired_ts = (now - ChronoDuration::days(8)).to_rfc3339();
        let fresh_ts = (now - ChronoDuration::days(1)).to_rfc3339();

        let make_meta = |item_id: &str| SegmentItemMeta {
            item_id: item_id.into(),
            item_type: "Episode".into(),
            series_id: "series-1".into(),
            series_key: "tmdb:12345".into(),
            series_name: "Demo Show".into(),
            episode_name: "Ep".into(),
            imdb_id: "tt1234567".into(),
            tmdb_id: 12345,
            tvdb_id: 0,
            season_number: 1,
            episode_number: 1,
            run_time_ms: 2_400_000,
        };

        // 1. Expired (>7d) missing row -> needs_backfill MUST become true
        store
            .upsert_media_segment(&MediaSegmentRow {
                id: 0,
                item_id: "ep-expired-missing".into(),
                series_id: "series-1".into(),
                series_key: "tmdb:12345".into(),
                series_name: "Demo Show".into(),
                episode_name: "Ep 1".into(),
                imdb_id: "tt1234567".into(),
                tmdb_id: 12345,
                season_number: 1,
                episode_number: 1,
                segment_type: TYPE_INTRO.into(),
                start_ms: 0,
                end_ms: 0,
                source: SOURCE_INTRODB.into(),
                confidence: 0.0,
                status: STATUS_MISSING.into(),
                anomaly_reason: String::new(),
                checked_at: expired_ts.clone(),
                created_at: expired_ts.clone(),
                updated_at: expired_ts.clone(),
            })
            .await
            .unwrap();
        sqlx::query(
            "UPDATE media_segments SET checked_at = ? WHERE item_id = 'ep-expired-missing'",
        )
        .bind(&expired_ts)
        .execute(store.pool())
        .await
        .unwrap();

        let res_expired = svc
            .resolve_for_item(&make_meta("ep-expired-missing"), &[])
            .await
            .unwrap();
        assert!(
            res_expired.needs_backfill,
            "expired (>7d) missing row must allow automatic recheck"
        );
        assert!(
            res_expired.has_expired_missing,
            "expired (>7d) missing row must set has_expired_missing = true"
        );

        // End-to-end check: a previously 'done' backfill queue entry is unblocked by recheck_done.
        store
            .enqueue_segment_backfill(
                &SegmentBackfillQueueRow {
                    item_id: "ep-expired-missing".into(),
                    status: "done".into(),
                    priority: 20,
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        assert!(
            store
                .enqueue_segment_backfill_recheck_done("ep-expired-missing", 80)
                .await
                .unwrap()
        );
        let requeued = store.claim_next_segment_backfill().await.unwrap().unwrap();
        assert_eq!(requeued.item_id, "ep-expired-missing");
        assert_eq!(requeued.priority, 80);

        // 2. Fresh (<7d) missing row -> needs_backfill MUST stay false, has_expired_missing false
        store
            .upsert_media_segment(&MediaSegmentRow {
                id: 0,
                item_id: "ep-fresh-missing".into(),
                series_id: "series-1".into(),
                series_key: "tmdb:12345".into(),
                series_name: "Demo Show".into(),
                episode_name: "Ep 2".into(),
                imdb_id: "tt1234567".into(),
                tmdb_id: 12345,
                season_number: 1,
                episode_number: 2,
                segment_type: TYPE_INTRO.into(),
                start_ms: 0,
                end_ms: 0,
                source: SOURCE_INTRODB.into(),
                confidence: 0.0,
                status: STATUS_MISSING.into(),
                anomaly_reason: String::new(),
                checked_at: fresh_ts.clone(),
                created_at: fresh_ts.clone(),
                updated_at: fresh_ts.clone(),
            })
            .await
            .unwrap();
        sqlx::query("UPDATE media_segments SET checked_at = ? WHERE item_id = 'ep-fresh-missing'")
            .bind(&fresh_ts)
            .execute(store.pool())
            .await
            .unwrap();

        let res_fresh = svc
            .resolve_for_item(&make_meta("ep-fresh-missing"), &[])
            .await
            .unwrap();
        assert!(
            !res_fresh.needs_backfill,
            "fresh (<7d) missing row must suppress backfill"
        );
        assert!(
            !res_fresh.has_expired_missing,
            "fresh (<7d) missing row must keep has_expired_missing = false"
        );

        // 3. Anomaly row (even older than 7d) -> needs_backfill & has_expired_missing MUST stay false
        store
            .upsert_media_segment(&MediaSegmentRow {
                id: 0,
                item_id: "ep-anomaly".into(),
                series_id: "series-1".into(),
                series_key: "tmdb:12345".into(),
                series_name: "Demo Show".into(),
                episode_name: "Ep 3".into(),
                imdb_id: "tt1234567".into(),
                tmdb_id: 12345,
                season_number: 1,
                episode_number: 3,
                segment_type: TYPE_INTRO.into(),
                start_ms: 0,
                end_ms: 500,
                source: SOURCE_INTRODB.into(),
                confidence: 0.5,
                status: STATUS_ANOMALY.into(),
                anomaly_reason: "duration too short".into(),
                checked_at: expired_ts.clone(),
                created_at: expired_ts.clone(),
                updated_at: expired_ts.clone(),
            })
            .await
            .unwrap();
        sqlx::query("UPDATE media_segments SET checked_at = ? WHERE item_id = 'ep-anomaly'")
            .bind(&expired_ts)
            .execute(store.pool())
            .await
            .unwrap();

        let res_anomaly = svc
            .resolve_for_item(&make_meta("ep-anomaly"), &[])
            .await
            .unwrap();
        assert!(
            !res_anomaly.needs_backfill,
            "anomaly row must still suppress automatic backfill"
        );
        assert!(
            !res_anomaly.has_expired_missing,
            "anomaly row must keep has_expired_missing = false"
        );
    }
}
