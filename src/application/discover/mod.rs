pub mod cn_hotlists;
pub mod collectors;
pub mod images;
pub mod types;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::fs;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock as AsyncRwLock};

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

#[derive(Clone)]
pub struct DiscoverChartsService {
    database: Database,
    access: MediaAccessService,
    plugins: PluginService,
    config_dir: Option<PathBuf>,
    network_proxy_url: Option<String>,
    hexgate: Arc<RwLock<Option<EmbeddedHexgateHandle>>>,
    memory_cache: Arc<AsyncRwLock<HashMap<String, CachedChartsSnapshot>>>,
    in_flight: Arc<AsyncMutex<HashMap<String, Arc<Notify>>>>,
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
            in_flight: Arc::new(AsyncMutex::new(HashMap::new())),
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
        let client = self
            .build_tmdb_client()
            .await
            .map_err(|_| DiscoverImageError::UpstreamFailed)?;
        self.images.fetch_tmdb_image(&client, size, path).await
    }

    /// Fetches a registered domestic CDN poster image via the safe token-gated proxy & disk cache.
    pub async fn fetch_remote_image(
        &self,
        token: &str,
    ) -> Result<CachedDiscoverImage, DiscoverImageError> {
        let client = self
            .build_direct_client()
            .map_err(|_| DiscoverImageError::UpstreamFailed)?;
        self.images.fetch_remote_image(&client, token).await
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
        let (notify, is_leader) = {
            let mut guard = self.in_flight.lock().await;
            if let Some(existing) = guard.get(lang) {
                (Arc::clone(existing), false)
            } else {
                let notify = Arc::new(Notify::new());
                guard.insert(lang.to_owned(), Arc::clone(&notify));
                (notify, true)
            }
        };

        if !is_leader {
            notify.notified().await;
            let guard = self.memory_cache.read().await;
            return guard.get(lang).cloned();
        }

        let result = self.fetch_fresh_snapshot(lang).await;

        if let Some(ref snap) = result {
            self.register_snapshot_remote_images(snap);
            {
                let mut guard = self.memory_cache.write().await;
                guard.insert(lang.to_owned(), snap.clone());
            }
            if let Some(disk_path) = self.snapshot_cache_path(lang)
                && let Ok(serialized) = serde_json::to_vec(snap)
            {
                let _ = write_bytes_atomic(&disk_path, &serialized).await;
            }
        }

        {
            let mut guard = self.in_flight.lock().await;
            guard.remove(lang);
        }
        notify.notify_waiters();

        result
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

        let any_items = lists.iter().any(|list| !list.items.is_empty());
        if !any_items {
            tracing::warn!(lang = %lang, "discover charts fetch returned zero items across all 10 lists");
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
        .or_else(|| self.network_proxy_url.clone());

        let builder = crate::network::client_builder_from_env_or(effective_proxy.as_deref())
            .unwrap_or_else(|_| Client::builder());
        builder.timeout(REQUEST_TIMEOUT).build()
    }

    fn build_direct_client(&self) -> Result<Client, reqwest::Error> {
        Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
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

pub(crate) fn normalize_lang(raw: Option<&str>) -> String {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "zh-CN".to_owned();
    };
    if val.len() <= 16
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        val.replace('_', "-")
    } else {
        "zh-CN".to_owned()
    }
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

    #[test]
    fn normalize_lang_accepts_bcp47_and_rejects_traversal() {
        assert_eq!(normalize_lang(None), "zh-CN");
        assert_eq!(normalize_lang(Some("zh-CN")), "zh-CN");
        assert_eq!(normalize_lang(Some("en_US")), "en-US");
        assert_eq!(normalize_lang(Some("../etc/passwd")), "zh-CN");
        assert_eq!(normalize_lang(Some("   ")), "zh-CN");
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
}
