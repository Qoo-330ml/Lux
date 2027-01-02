pub mod cn_hotlists;
pub mod collectors;
pub mod images;
pub mod types;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock};
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::fs;
use tokio::sync::{Notify, RwLock as AsyncRwLock, futures::OwnedNotified};

use crate::application::{
    access::{AccessPrincipal, MediaAccessService},
    hexgate::EmbeddedHexgateHandle,
    plugins::PluginService,
};
use crate::storage::Database;

use self::cn_hotlists::fetch_cn_hotlists;
use self::collectors::{enrich_cn_lists_with_tmdb, fetch_global_charts};
use self::images::{CachedDiscoverImage, DiscoverImageError, DiscoverImageProxy};
use self::types::{CachedChartsSnapshot, RawChartItem, RawChartList};
pub use self::types::{
    DiscoverChartItem, DiscoverChartKind, DiscoverChartList, DiscoverChartsResponse,
};

const TMDB_PLUGIN_ID: &str = "org.lux.tmdb";
/// Freshness window for Discover snapshots (6 hours). Older snapshots trigger stale-while-revalidate.
const SNAPSHOT_TTL_SECS: i64 = 6 * 60 * 60;
/// Maximum age for serving a stale snapshot while refreshing in the background (7 days).
const SNAPSHOT_MAX_STALE_SECS: i64 = 7 * 24 * 60 * 60;
/// Minimum interval between explicit user-triggered refreshes per language (30 seconds).
const MIN_MANUAL_REFRESH_INTERVAL_SECS: i64 = 30;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CACHED_PROXY_CLIENTS: usize = 8;

#[derive(Default)]
struct CachedProxyClients {
    entries: HashMap<(Option<String>, Duration), Client>,
    lru: VecDeque<(Option<String>, Duration)>,
}

impl CachedProxyClients {
    fn get(&mut self, key: &(Option<String>, Duration)) -> Option<Client> {
        let client = self.entries.get(key)?.clone();
        if let Some(pos) = self.lru.iter().position(|existing| existing == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.clone());
        Some(client)
    }

    fn insert(&mut self, key: (Option<String>, Duration), client: Client) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = client;
            if let Some(pos) = self.lru.iter().position(|k| k == &key) {
                self.lru.remove(pos);
            }
            self.lru.push_back(key);
            return;
        }
        while self.entries.len() >= MAX_CACHED_PROXY_CLIENTS {
            let Some(evicted) = self.lru.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }
        self.lru.push_back(key.clone());
        self.entries.insert(key, client);
    }
}

#[derive(Clone, Debug)]
pub enum DiscoverServiceError {
    Storage(String),
}

impl std::fmt::Display for DiscoverServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(msg) => write!(f, "discover storage error: {msg}"),
        }
    }
}

impl std::error::Error for DiscoverServiceError {}

struct DiscoverInflightSlot {
    notify: Arc<Notify>,
    outcome: StdMutex<Option<Option<CachedChartsSnapshot>>>,
}

impl DiscoverInflightSlot {
    fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            outcome: StdMutex::new(None),
        }
    }

    fn set_outcome(&self, result: Option<CachedChartsSnapshot>) {
        let mut guard = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(result);
    }

    fn get_outcome(&self) -> Option<Option<CachedChartsSnapshot>> {
        self.outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct DiscoverInflightGuard {
    in_flight: Arc<StdMutex<HashMap<String, Arc<DiscoverInflightSlot>>>>,
    lang: String,
    slot: Arc<DiscoverInflightSlot>,
}

impl Drop for DiscoverInflightGuard {
    fn drop(&mut self) {
        {
            let mut guard = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .get(&self.lang)
                .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            {
                guard.remove(&self.lang);
            }
        }
        self.slot.notify.notify_waiters();
    }
}

#[derive(Clone)]
pub struct DiscoverChartsService {
    database: Database,
    access: MediaAccessService,
    plugins: PluginService,
    config_dir: Option<PathBuf>,
    network_proxy_url: Option<String>,
    hexgate: Arc<RwLock<Option<EmbeddedHexgateHandle>>>,
    memory_cache: Arc<AsyncRwLock<HashMap<String, CachedChartsSnapshot>>>,
    in_flight: Arc<StdMutex<HashMap<String, Arc<DiscoverInflightSlot>>>>,
    direct_client: Arc<OnceLock<Client>>,
    proxy_clients: Arc<StdMutex<CachedProxyClients>>,
    images: DiscoverImageProxy,
}

impl DiscoverChartsService {
    pub fn new(
        database: Database,
        access: MediaAccessService,
        plugins: PluginService,
        config_dir: Option<PathBuf>,
        network_proxy_url: Option<String>,
    ) -> Self {
        let images = DiscoverImageProxy::new(config_dir.as_ref());
        Self {
            database,
            access,
            plugins,
            config_dir,
            network_proxy_url,
            hexgate: Arc::new(RwLock::new(None)),
            memory_cache: Arc::new(AsyncRwLock::new(HashMap::new())),
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
            direct_client: Arc::new(OnceLock::new()),
            proxy_clients: Arc::new(StdMutex::new(CachedProxyClients::default())),
            images,
        }
    }

    pub fn set_hexgate(&self, handle: Option<EmbeddedHexgateHandle>) {
        let mut guard = self
            .hexgate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = handle;
    }

    /// Returns the 10 Discover charts enriched with the caller's Lux library matches and
    /// (for administrators) embedded subscription status.
    pub async fn get_charts(
        &self,
        principal: AccessPrincipal,
        raw_lang: Option<&str>,
    ) -> Result<DiscoverChartsResponse, DiscoverServiceError> {
        let lang = normalize_lang(raw_lang);
        let now = now_unix_secs();

        let existing = self.load_cached_snapshot(&lang).await;
        let (snapshot, stale) = match existing {
            Some(snap) if now.saturating_sub(snap.updated_at_unix) < SNAPSHOT_TTL_SECS => {
                (snap, false)
            }
            Some(snap) if now.saturating_sub(snap.updated_at_unix) < SNAPSHOT_MAX_STALE_SECS => {
                // Serve stale data immediately and kick off a coalesced background refresh.
                let service = self.clone();
                let bg_lang = lang.clone();
                tokio::spawn(async move {
                    let _ = service.refresh_snapshot_coalesced(&bg_lang).await;
                });
                (snap, true)
            }
            fallback => {
                let refreshed = self.refresh_snapshot_coalesced(&lang).await;
                match refreshed {
                    Some(snap) => (snap, false),
                    None => match fallback {
                        Some(old) => (old, true),
                        None => (empty_snapshot(&lang), true),
                    },
                }
            }
        };

        let tmdb_configured = self.resolve_tmdb_api_key().await.is_some();
        self.project_for_user(principal, snapshot, stale, tmdb_configured)
            .await
    }

    /// Explicitly refreshes the 10 Discover charts (subject to a short per-language cooldown to
    /// protect upstream endpoints from rapid repeated clicks).
    pub async fn refresh_charts(
        &self,
        principal: AccessPrincipal,
        raw_lang: Option<&str>,
    ) -> Result<DiscoverChartsResponse, DiscoverServiceError> {
        let lang = normalize_lang(raw_lang);
        let now = now_unix_secs();

        let snapshot = if let Some(snap) = self.load_cached_snapshot(&lang).await
            && now.saturating_sub(snap.updated_at_unix) < MIN_MANUAL_REFRESH_INTERVAL_SECS
        {
            snap
        } else {
            match self.refresh_snapshot_coalesced(&lang).await {
                Some(snap) => snap,
                None => self
                    .load_cached_snapshot(&lang)
                    .await
                    .unwrap_or_else(|| empty_snapshot(&lang)),
            }
        };

        let tmdb_configured = self.resolve_tmdb_api_key().await.is_some();
        self.project_for_user(principal, snapshot, false, tmdb_configured)
            .await
    }

    /// Fetches a TMDb chart image via the safe allowlisted proxy & disk cache.
    pub async fn fetch_tmdb_image(
        &self,
        size: &str,
        path: &str,
    ) -> Result<CachedDiscoverImage, DiscoverImageError> {
        self.images
            .fetch_tmdb_image_with(size, path, || async {
                self.build_tmdb_client()
                    .await
                    .map_err(|_| DiscoverImageError::UpstreamFailed)
            })
            .await
    }

    /// Fetches a registered domestic CDN poster image via the safe token-gated proxy & disk cache.
    pub async fn fetch_remote_image(
        &self,
        token: &str,
    ) -> Result<CachedDiscoverImage, DiscoverImageError> {
        self.images
            .fetch_remote_image_with(token, || async {
                self.build_direct_client()
                    .map_err(|_| DiscoverImageError::UpstreamFailed)
            })
            .await
    }

    async fn load_cached_snapshot(&self, lang: &str) -> Option<CachedChartsSnapshot> {
        {
            let guard = self.memory_cache.read().await;
            if let Some(snap) = guard.get(lang) {
                return Some(snap.clone());
            }
        }
        let disk_path = self.snapshot_cache_path(lang)?;
        let raw = fs::read_to_string(&disk_path).await.ok()?;
        let parsed = serde_json::from_str::<CachedChartsSnapshot>(&raw).ok()?;
        self.register_snapshot_remote_images(&parsed);
        {
            let mut guard = self.memory_cache.write().await;
            guard.insert(lang.to_owned(), parsed.clone());
        }
        Some(parsed)
    }

    async fn refresh_snapshot_coalesced(&self, lang: &str) -> Option<CachedChartsSnapshot> {
        self.refresh_snapshot_coalesced_with(lang, || self.fetch_fresh_snapshot(lang))
            .await
    }

    async fn refresh_snapshot_coalesced_with<F, Fut>(
        &self,
        lang: &str,
        mut fetch: F,
    ) -> Option<CachedChartsSnapshot>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<CachedChartsSnapshot>>,
    {
        enum CoalesceRole {
            Leader(DiscoverInflightGuard),
            Follower {
                slot: Arc<DiscoverInflightSlot>,
                notified: Pin<Box<OwnedNotified>>,
            },
        }

        loop {
            let role = {
                let mut guard = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(existing) = guard.get(lang) {
                    let slot = Arc::clone(existing);
                    let mut notified = Box::pin(Arc::clone(&slot.notify).notified_owned());
                    // Register before releasing `in_flight` so `DiscoverInflightGuard::drop`
                    // cannot call `notify_waiters()` before this waiter starts listening.
                    notified.as_mut().enable();
                    CoalesceRole::Follower { slot, notified }
                } else {
                    let slot = Arc::new(DiscoverInflightSlot::new());
                    guard.insert(lang.to_owned(), Arc::clone(&slot));
                    CoalesceRole::Leader(DiscoverInflightGuard {
                        in_flight: Arc::clone(&self.in_flight),
                        lang: lang.to_owned(),
                        slot,
                    })
                }
            };

            match role {
                CoalesceRole::Follower { slot, notified } => {
                    notified.await;
                    if let Some(outcome) = slot.get_outcome() {
                        return outcome;
                    }
                    // The leader was cancelled before completing; loop to re-elect a leader or
                    // join another active leader cleanly instead of hanging.
                }
                CoalesceRole::Leader(guard) => {
                    let result = fetch().await;

                    if let Some(ref snap) = result {
                        self.register_snapshot_remote_images(snap);
                        {
                            let mut cache = self.memory_cache.write().await;
                            cache.insert(lang.to_owned(), snap.clone());
                        }
                        if let Some(disk_path) = self.snapshot_cache_path(lang)
                            && let Ok(serialized) = serde_json::to_vec(snap)
                        {
                            let _ = write_bytes_atomic(&disk_path, &serialized).await;
                        }
                    }

                    guard.slot.set_outcome(result.clone());
                    drop(guard);
                    return result;
                }
            }
        }
    }

    async fn fetch_fresh_snapshot(&self, lang: &str) -> Option<CachedChartsSnapshot> {
        let tmdb_client = self.build_tmdb_client().await.ok()?;
        let direct_client = self.build_direct_client().ok()?;
        let tmdb_key = self.resolve_tmdb_api_key().await;
        let trakt_key = resolve_trakt_api_key();

        let (global_lists, mut cn_lists) = tokio::join!(
            fetch_global_charts(
                &tmdb_client,
                tmdb_key.as_deref(),
                trakt_key.as_deref(),
                lang
            ),
            fetch_cn_hotlists(&direct_client, &tmdb_client, tmdb_key.as_deref(), lang),
        );

        if let Some(ref key) = tmdb_key {
            enrich_cn_lists_with_tmdb(&tmdb_client, key, lang, &mut cn_lists).await;
        }

        let mut lists = Vec::with_capacity(global_lists.len() + cn_lists.len());
        lists.extend(global_lists);
        lists.extend(cn_lists);

        build_fresh_snapshot(lang, lists)
    }

    fn register_snapshot_remote_images(&self, snapshot: &CachedChartsSnapshot) {
        for list in &snapshot.lists {
            for item in &list.items {
                if item.tmdb_poster_path.is_none()
                    && let Some(ref remote_url) = item.remote_poster_url
                {
                    let _ = self
                        .images
                        .register_remote_url(remote_url, item.remote_referer.as_deref());
                }
            }
        }
    }

    async fn project_for_user(
        &self,
        principal: AccessPrincipal,
        snapshot: CachedChartsSnapshot,
        stale: bool,
        tmdb_configured: bool,
    ) -> Result<DiscoverChartsResponse, DiscoverServiceError> {
        let tmdb_ids: Vec<i64> = snapshot
            .lists
            .iter()
            .flat_map(|list| list.items.iter())
            .filter_map(|item| item.tmdb_id)
            .filter(|&id| id > 0)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let accessible_libraries = self
            .access
            .accessible_library_ids(principal)
            .await
            .map_err(|err| DiscoverServiceError::Storage(err.to_string()))?;

        let local_matches = self
            .database
            .find_active_library_items_by_tmdb_ids(&tmdb_ids, &accessible_libraries)
            .await
            .map_err(|err| DiscoverServiceError::Storage(err.to_string()))?;

        let subscription_matches = if principal.is_admin {
            self.load_active_subscriptions_by_tmdb().await
        } else {
            HashMap::new()
        };

        let lists = snapshot
            .lists
            .into_iter()
            .map(|raw_list| DiscoverChartList {
                id: raw_list.id,
                title: raw_list.title,
                category: raw_list.category,
                source: raw_list.source,
                items: raw_list
                    .items
                    .into_iter()
                    .map(|raw_item| {
                        self.project_item(raw_item, &local_matches, &subscription_matches)
                    })
                    .collect(),
            })
            .collect();

        Ok(DiscoverChartsResponse {
            lang: snapshot.lang,
            updated_at: snapshot.updated_at,
            stale,
            tmdb_configured,
            lists,
        })
    }

    fn project_item(
        &self,
        item: RawChartItem,
        local_matches: &HashMap<(String, i64), String>,
        subscription_matches: &HashMap<(String, i64), i64>,
    ) -> DiscoverChartItem {
        let local_item_id = item.tmdb_id.and_then(|tid| {
            local_matches
                .get(&(item.kind.lux_item_type().to_owned(), tid))
                .cloned()
        });
        let subscription_id = item.tmdb_id.and_then(|tid| {
            subscription_matches
                .get(&(item.kind.hexgate_kind().to_owned(), tid))
                .copied()
        });

        let poster_url = item
            .tmdb_poster_path
            .as_deref()
            .and_then(|path| DiscoverImageProxy::tmdb_proxy_url("w500", path))
            .or_else(|| {
                item.remote_poster_url.as_deref().and_then(|url| {
                    self.images
                        .register_remote_url(url, item.remote_referer.as_deref())
                })
            });

        let backdrop_url = item
            .tmdb_backdrop_path
            .as_deref()
            .and_then(|path| DiscoverImageProxy::tmdb_proxy_url("w1280", path));

        DiscoverChartItem {
            id: item.id,
            tmdb_id: item.tmdb_id,
            kind: item.kind,
            title: item.title,
            original_title: item.original_title,
            year: item.year,
            rating: item.rating,
            votes: item.votes,
            overview: item.overview,
            genres: item.genres,
            release_date: item.release_date,
            poster_url,
            backdrop_url,
            rank: item.rank,
            heat_score: item.heat_score,
            heat_label: item.heat_label,
            platforms: item.platforms,
            local_item_id,
            subscribed: subscription_id.is_some(),
            subscription_id,
        }
    }

    async fn load_active_subscriptions_by_tmdb(&self) -> HashMap<(String, i64), i64> {
        let handle = {
            let guard = self
                .hexgate
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let Some(handle) = handle else {
            return HashMap::new();
        };
        let store = &handle.state().store;
        let Ok(subs) = store.list_subscriptions().await else {
            return HashMap::new();
        };
        let media_ids: Vec<i64> = subs.iter().map(|s| s.media_item_id).collect();
        if media_ids.is_empty() {
            return HashMap::new();
        }
        let Ok(media_map) = store.list_media_items_by_ids(&media_ids).await else {
            return HashMap::new();
        };

        let mut out = HashMap::new();
        for sub in subs {
            if sub.status.eq_ignore_ascii_case("deleted")
                || sub.status.eq_ignore_ascii_case("cancelled")
            {
                continue;
            }
            if let Some(media) = media_map.get(&sub.media_item_id)
                && media.tmdb_id > 0
            {
                let kind = if media.kind.eq_ignore_ascii_case("movie") {
                    "movie".to_owned()
                } else {
                    "tv".to_owned()
                };
                out.entry((kind, media.tmdb_id)).or_insert(sub.id);
            }
        }
        out
    }

    async fn resolve_tmdb_api_key(&self) -> Option<String> {
        if let Ok(values) = self.plugins.plugin_config_values(TMDB_PLUGIN_ID).await {
            for key in ["apiKey", "api_key", "tmdbApiKey", "tmdb_api_key"] {
                if let Some(raw) = values.get(key).and_then(Value::as_str) {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
        }

        {
            let guard = self
                .hexgate
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(handle) = guard.as_ref() {
                let cfg = handle.state().config.read();
                let key = cfg.organizer.tmdb_api_key.trim();
                if !key.is_empty() {
                    return Some(key.to_owned());
                }
            }
        }

        std::env::var("TMDB_API_KEY")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    async fn build_tmdb_client(&self) -> Result<Client, reqwest::Error> {
        let effective_proxy = crate::application::settings::resolve_effective_outbound_proxy_url(
            self.config_dir.as_deref(),
        )
        .await
        .or_else(|| self.network_proxy_url.clone())
        .map(|proxy| proxy.trim().to_owned())
        .filter(|proxy| !proxy.is_empty());

        let key = (effective_proxy.clone(), REQUEST_TIMEOUT);
        {
            let mut pool = self
                .proxy_clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(client) = pool.get(&key) {
                return Ok(client);
            }
        }

        let builder = crate::network::client_builder_from_env_or(effective_proxy.as_deref())
            .unwrap_or_else(|_| Client::builder());
        let client = builder.timeout(REQUEST_TIMEOUT).build()?;
        {
            let mut pool = self
                .proxy_clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pool.insert(key, client.clone());
        }
        Ok(client)
    }

    fn build_direct_client(&self) -> Result<Client, reqwest::Error> {
        if let Some(client) = self.direct_client.get() {
            return Ok(client.clone());
        }
        let client = Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(self.direct_client.get_or_init(|| client).clone())
    }

    fn snapshot_cache_path(&self, lang: &str) -> Option<PathBuf> {
        let dir = self.config_dir.as_ref()?;
        Some(
            dir.join("cache")
                .join("discover")
                .join(format!("charts_{lang}.json")),
        )
    }
}

fn resolve_trakt_api_key() -> Option<String> {
    std::env::var("TRAKT_API_KEY")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn now_unix_secs() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn build_fresh_snapshot(lang: &str, lists: Vec<RawChartList>) -> Option<CachedChartsSnapshot> {
    let any_items = lists.iter().any(|list| !list.items.is_empty());
    if !any_items {
        tracing::warn!(lang = %lang, "discover charts fetch returned zero items across all 10 lists");
        return None;
    }

    let now = OffsetDateTime::now_utc();
    let updated_at = now
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned());

    Some(CachedChartsSnapshot {
        lang: lang.to_owned(),
        updated_at_unix: now.unix_timestamp(),
        updated_at,
        lists,
    })
}

pub(crate) fn normalize_lang(raw: Option<&str>) -> String {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "zh-CN".to_owned();
    };
    let normalized = val.replace('_', "-").to_ascii_lowercase();
    let canonical = match normalized.as_str() {
        "zh" | "zh-cn" | "zh-hans" | "zh-hans-cn" | "zh-sg" => "zh-CN",
        "zh-tw" | "zh-hant" | "zh-hant-tw" => "zh-TW",
        "zh-hk" | "zh-hant-hk" | "zh-mo" => "zh-HK",
        "en" | "en-us" => "en-US",
        "en-gb" => "en-GB",
        "ja" | "ja-jp" => "ja-JP",
        "ko" | "ko-kr" => "ko-KR",
        "fr" | "fr-fr" => "fr-FR",
        "de" | "de-de" => "de-DE",
        "es" | "es-es" => "es-ES",
        _ => "zh-CN",
    };
    canonical.to_owned()
}

fn empty_snapshot(lang: &str) -> CachedChartsSnapshot {
    let now = OffsetDateTime::now_utc();
    let updated_at = now
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned());
    let specs = [
        ("trending", "本周热门趋势", "global"),
        ("hot", "全网热播", "global"),
        ("new", "最新上线", "global"),
        ("cn_all", "国内全网热播", "cn"),
        ("cn_douban", "豆瓣热门", "cn"),
        ("cn_iqiyi", "爱奇艺热播", "cn"),
        ("cn_tencent", "腾讯视频热播", "cn"),
        ("cn_youku", "优酷热播", "cn"),
        ("cn_bilibili", "B站热播", "cn"),
        ("cn_mgtv", "芒果TV热播", "cn"),
    ];
    CachedChartsSnapshot {
        lang: lang.to_owned(),
        updated_at_unix: 0,
        updated_at,
        lists: specs
            .into_iter()
            .map(|(id, title, category)| RawChartList {
                id: id.to_owned(),
                title: title.to_owned(),
                category: category.to_owned(),
                source: "empty".to_owned(),
                items: Vec::new(),
            })
            .collect(),
    }
}

async fn write_bytes_atomic(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("charts"),
        uuid::Uuid::new_v4()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes).await?;
    if let Err(err) = fs::rename(&tmp_path, path).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn sample_chart_item(id: &str, title: &str) -> RawChartItem {
        RawChartItem {
            id: id.to_owned(),
            tmdb_id: Some(100),
            kind: DiscoverChartKind::Movie,
            title: title.to_owned(),
            original_title: None,
            year: Some(2025),
            rating: Some(8.2),
            votes: Some(1200),
            overview: None,
            genres: Vec::new(),
            release_date: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            remote_poster_url: None,
            remote_referer: None,
            rank: 1,
            heat_score: None,
            heat_label: None,
            platforms: Vec::new(),
        }
    }

    fn sample_non_empty_snapshot(lang: &str, title: &str) -> CachedChartsSnapshot {
        CachedChartsSnapshot {
            lang: lang.to_owned(),
            updated_at_unix: now_unix_secs(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
            lists: vec![RawChartList {
                id: "trending".to_owned(),
                title: "Trending".to_owned(),
                category: "global".to_owned(),
                source: "tmdb".to_owned(),
                items: vec![sample_chart_item("movie-1", title)],
            }],
        }
    }

    async fn test_discover_service(
        temp_dir: &tempfile::TempDir,
    ) -> Result<DiscoverChartsService, Box<dyn std::error::Error>> {
        let config_dir = temp_dir.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let access = MediaAccessService::new(database.clone());
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );
        Ok(DiscoverChartsService::new(
            database,
            access,
            plugins,
            Some(config_dir),
            None,
        ))
    }

    #[test]
    fn normalize_lang_accepts_allowlisted_locales_and_bounds_unknowns() {
        assert_eq!(normalize_lang(None), "zh-CN");
        assert_eq!(normalize_lang(Some("zh-CN")), "zh-CN");
        assert_eq!(normalize_lang(Some("zh")), "zh-CN");
        assert_eq!(normalize_lang(Some("zh_TW")), "zh-TW");
        assert_eq!(normalize_lang(Some("zh-hk")), "zh-HK");
        assert_eq!(normalize_lang(Some("en_US")), "en-US");
        assert_eq!(normalize_lang(Some("en")), "en-US");
        assert_eq!(normalize_lang(Some("en-gb")), "en-GB");
        assert_eq!(normalize_lang(Some("ja")), "ja-JP");
        assert_eq!(normalize_lang(Some("ja-JP")), "ja-JP");
        assert_eq!(normalize_lang(Some("ko")), "ko-KR");
        assert_eq!(normalize_lang(Some("ko_KR")), "ko-KR");
        assert_eq!(normalize_lang(Some("fr")), "fr-FR");
        assert_eq!(normalize_lang(Some("de-DE")), "de-DE");
        assert_eq!(normalize_lang(Some("es-es")), "es-ES");
        assert_eq!(normalize_lang(Some("../etc/passwd")), "zh-CN");
        assert_eq!(normalize_lang(Some("   ")), "zh-CN");
        assert_eq!(normalize_lang(Some("xx-YY")), "zh-CN");
        assert_eq!(normalize_lang(Some("unbounded-key-1")), "zh-CN");
    }

    #[test]
    fn build_fresh_snapshot_rejects_empty_lists() {
        let empty_lists = empty_snapshot("zh-CN").lists;
        assert!(build_fresh_snapshot("zh-CN", empty_lists).is_none());

        let populated_lists = vec![RawChartList {
            id: "trending".to_owned(),
            title: "Trending".to_owned(),
            category: "global".to_owned(),
            source: "tmdb".to_owned(),
            items: vec![sample_chart_item("movie-1", "Dune")],
        }];
        let snapshot = build_fresh_snapshot("en-US", populated_lists)
            .expect("non-empty lists must produce a cached snapshot");
        assert_eq!(snapshot.lang, "en-US");
        assert_eq!(snapshot.lists.len(), 1);
    }

    #[test]
    fn empty_snapshot_contains_all_ten_charts_in_order() {
        let snap = empty_snapshot("zh-CN");
        let ids: Vec<&str> = snap.lists.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "trending",
                "hot",
                "new",
                "cn_all",
                "cn_douban",
                "cn_iqiyi",
                "cn_tencent",
                "cn_youku",
                "cn_bilibili",
                "cn_mgtv",
            ]
        );
    }

    #[tokio::test]
    async fn cancelling_leader_wakes_waiter_and_releases_in_flight()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let service = test_discover_service(&temp_dir).await?;

        let leader_started = Arc::new(Notify::new());
        let leader_started_tx = Arc::clone(&leader_started);
        let leader_service = service.clone();
        let leader_task = tokio::spawn(async move {
            leader_service
                .refresh_snapshot_coalesced_with("zh-CN", move || {
                    let started = Arc::clone(&leader_started_tx);
                    async move {
                        started.notify_one();
                        std::future::pending::<Option<CachedChartsSnapshot>>().await
                    }
                })
                .await
        });

        leader_started.notified().await;
        assert!(
            service
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key("zh-CN")
        );

        let follower_service = service.clone();
        let follower_task = tokio::spawn(async move {
            follower_service
                .refresh_snapshot_coalesced_with("zh-CN", || async {
                    Some(sample_non_empty_snapshot("zh-CN", "Recovered Title"))
                })
                .await
        });

        // Give the follower a chance to register on the leader's in-flight slot.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(15)).await;

        leader_task.abort();
        let _ = leader_task.await;

        let recovered = tokio::time::timeout(Duration::from_secs(2), follower_task)
            .await
            .expect("follower must wake when leader is cancelled")?
            .expect("follower retry must succeed after leader cancellation");
        assert_eq!(recovered.lists[0].items[0].title, "Recovered Title");
        assert!(
            service
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "in_flight map must be empty after leader cancellation and follower completion"
        );
        Ok(())
    }

    #[tokio::test]
    async fn empty_refresh_result_preserves_existing_cached_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let service = test_discover_service(&temp_dir).await?;

        let existing = sample_non_empty_snapshot("zh-CN", "Cached Film");
        {
            let mut cache = service.memory_cache.write().await;
            cache.insert("zh-CN".to_owned(), existing);
        }

        let refreshed = service
            .refresh_snapshot_coalesced_with("zh-CN", || async { None })
            .await;
        assert!(refreshed.is_none());

        let cached = service
            .load_cached_snapshot("zh-CN")
            .await
            .expect("existing valid cache must remain intact");
        assert_eq!(cached.lists[0].items[0].title, "Cached Film");
        Ok(())
    }
}
