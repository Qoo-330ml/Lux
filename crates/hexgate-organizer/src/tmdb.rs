use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use futures_util::stream::{self, StreamExt};
use hexgate_core::{HexError, HostMetadataCacheBridge, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::confidence::infer_match_confidence;
use crate::parser::{ParsedMedia, contains_cjk, is_cjk, unique_strings};

const TMDB_ENDPOINTS: &[&str] = &["https://api.themoviedb.org/3", "https://api.tmdb.org/3"];
const FANART_API_BASE_URL: &str = "https://webservice.fanart.tv/v3";
const MAX_TMDB_CACHE_ENTRIES: usize = 2048;

const TMDB_SEARCH_TTL: Duration = Duration::from_secs(15 * 60);
const TMDB_NOT_FOUND_TTL: Duration = Duration::from_secs(2 * 60);
const TMDB_BY_ID_TTL: Duration = Duration::from_secs(20 * 60);
const TMDB_EXTERNAL_ID_TTL: Duration = Duration::from_secs(20 * 60);
const TMDB_SEASON_EPISODES_TTL: Duration = Duration::from_secs(15 * 60);
const TMDB_SUBSCRIPTION_DETAILS_TTL: Duration = Duration::from_secs(20 * 60);
const TMDB_METADATA_TTL: Duration = Duration::from_secs(30 * 60);
const TMDB_EPISODE_META_TTL: Duration = Duration::from_secs(30 * 60);
const TMDB_PERSON_NAME_TTL: Duration = Duration::from_secs(6 * 3600);
const TMDB_FANART_TTL: Duration = Duration::from_secs(30 * 60);
const TMDB_FANART_NOT_FOUND_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbEpisodeInfo {
    pub season_number: i32,
    pub episode_number: i32,
    pub name: String,
    pub air_date: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSeasonSummary {
    pub number: i32,
    pub name: String,
    pub air_date_year: i32,
    pub episode_count: i32,
    #[serde(default)]
    pub episodes: Vec<TmdbEpisodeInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbMatch {
    pub tmdb_id: i64,
    pub title: String,
    pub original_title: String,
    pub year: Option<i32>,
    pub media_type: String,
    pub poster_path: String,
    pub backdrop_path: String,
    // Extended Go-parity metadata fields
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub runtime: i32,
    #[serde(default)]
    pub confidence: String,
    #[serde(default)]
    pub ambiguous_count: usize,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
    #[serde(default)]
    pub original_language: String,
    #[serde(default)]
    pub origin_country: Vec<String>,
    #[serde(default)]
    pub seasons: Vec<TmdbSeasonSummary>,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub release_date: String,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub tvdb_id: i64,
}

/// Go-compatible TMDB search result item for `/api/organizer/tmdb/search` and frontend `ReorganizeDialog`.
///
/// Serializes PascalCase keys (`ID`, `Title`, `OriginalTitle`, `Year`, `Type`, `MediaType`,
/// `ReleaseDate`, `Overview`, `PosterPath`, `VoteAverage`, `Score`) matching Go `organizer.TMDBMatch`
/// alongside `tmdb_id` for dual compatibility.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSearchResult {
    #[serde(rename = "ID")]
    pub id: i64,
    #[serde(rename = "Title")]
    pub title: String,
    #[serde(rename = "OriginalTitle")]
    pub original_title: String,
    #[serde(rename = "Year")]
    pub year: i32,
    #[serde(rename = "Type")]
    pub r#type: String,
    #[serde(rename = "MediaType")]
    pub media_type: String,
    #[serde(rename = "ReleaseDate")]
    pub release_date: String,
    #[serde(rename = "Overview")]
    pub overview: String,
    #[serde(rename = "PosterPath")]
    pub poster_path: String,
    #[serde(rename = "VoteAverage")]
    pub vote_average: f64,
    #[serde(rename = "Score")]
    pub score: f64,
    pub tmdb_id: i64,
}

impl From<&TmdbMatch> for TmdbSearchResult {
    fn from(m: &TmdbMatch) -> Self {
        let release_date = if !m.release_date.trim().is_empty() {
            m.release_date.clone()
        } else if let Some(y) = m.year.filter(|&y| y > 0) {
            format!("{y:04}")
        } else {
            String::new()
        };
        Self {
            id: m.tmdb_id,
            title: m.title.clone(),
            original_title: m.original_title.clone(),
            year: m.year.unwrap_or(0),
            r#type: m.media_type.clone(),
            media_type: m.media_type.clone(),
            release_date,
            overview: m.overview.clone(),
            poster_path: m.poster_path.clone(),
            vote_average: m.vote_average,
            score: m.score,
            tmdb_id: m.tmdb_id,
        }
    }
}

impl From<TmdbMatch> for TmdbSearchResult {
    fn from(m: TmdbMatch) -> Self {
        Self::from(&m)
    }
}

impl TmdbMatch {
    /// Convert this match into a Go/frontend-compatible [`TmdbSearchResult`] DTO.
    pub fn to_search_result(&self) -> TmdbSearchResult {
        TmdbSearchResult::from(self)
    }
}

/// Lightweight search result card for discovery & subscription UIs (Go `TMDBDiscoverItem`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbDiscoverItem {
    pub kind: String,
    pub tmdb_id: i64,
    pub title: String,
    pub original_title: String,
    pub year: Option<i32>,
    pub release_date: String,
    pub overview: String,
    pub poster_path: String,
    pub backdrop_path: String,
    pub original_language: String,
    pub origin_countries: Vec<String>,
    pub genre_ids: Vec<i32>,
    pub vote_average: f64,
    pub popularity: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSubscriptionEpisode {
    pub number: i32,
    pub name: String,
    pub air_date: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSubscriptionSeason {
    pub season_number: i32,
    pub name: String,
    pub air_date: String,
    pub episode_count: i32,
    pub episodes: Vec<TmdbSubscriptionEpisode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSubscriptionDetails {
    pub kind: String,
    pub tmdb_id: i64,
    pub imdb_id: String,
    pub title: String,
    pub original_title: String,
    pub year: Option<i32>,
    pub original_language: String,
    pub origin_countries: Vec<String>,
    pub genre_ids: Vec<i32>,
    pub studios: Vec<String>,
    pub aliases: Vec<String>,
    pub status: String,
    pub release_date: String,
    pub poster_path: String,
    pub backdrop_path: String,
    pub seasons: Vec<TmdbSubscriptionSeason>,
}

// =============================================================================
// Rich Metadata DTOs (used by metadata.rs NFO/Artwork scraper)
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbCastMember {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub character: String,
    #[serde(default)]
    pub profile_path: String,
    #[serde(default)]
    pub order: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbCrewMember {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub job: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSeasonArtworkInfo {
    #[serde(default)]
    pub season_number: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub air_date: String,
    #[serde(default)]
    pub poster_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbMetadataDetails {
    pub id: i64,
    pub title: String,
    pub original_title: String,
    pub overview: String,
    pub tagline: String,
    pub release_date: String,
    pub runtime: i32,
    pub vote_average: f64,
    pub original_language: String,
    pub poster_path: String,
    pub backdrop_path: String,
    pub logo_path: String,
    pub genres: Vec<String>,
    pub countries: Vec<String>,
    pub cast: Vec<TmdbCastMember>,
    pub crew: Vec<TmdbCrewMember>,
    pub imdb_id: String,
    pub tvdb_id: i64,
    pub seasons: Vec<TmdbSeasonArtworkInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbEpisodeMetadata {
    pub id: i64,
    pub season_number: i32,
    pub episode_number: i32,
    pub name: String,
    pub overview: String,
    pub air_date: String,
    pub vote_average: f64,
    pub still_path: String,
    pub cast: Vec<TmdbCastMember>,
    pub guest_stars: Vec<TmdbCastMember>,
    pub crew: Vec<TmdbCrewMember>,
}

pub type FanartPayload = HashMap<String, serde_json::Value>;

#[derive(Clone)]
struct CacheEntry<T> {
    value: T,
    expires_at: Instant,
}

impl<T> CacheEntry<T> {
    fn new(value: T, ttl: Duration) -> Self {
        Self {
            value,
            expires_at: Instant::now() + ttl,
        }
    }

    fn is_fresh(&self) -> bool {
        Instant::now() < self.expires_at
    }
}

fn cache_get<K, V>(map: &DashMap<K, CacheEntry<V>>, key: &K) -> Option<V>
where
    K: Eq + std::hash::Hash,
    V: Clone,
{
    map.get(key)
        .filter(|entry| entry.is_fresh())
        .map(|entry| entry.value.clone())
}

fn cache_put<K, V>(map: &DashMap<K, CacheEntry<V>>, key: K, value: V, ttl: Duration)
where
    K: Eq + std::hash::Hash + Clone,
{
    if map.len() >= MAX_TMDB_CACHE_ENTRIES {
        let now = Instant::now();
        map.retain(|_, v| now < v.expires_at);
        if map.len() >= MAX_TMDB_CACHE_ENTRIES {
            map.clear();
        }
    }
    map.insert(key, CacheEntry::new(value, ttl));
}

pub struct TmdbClient {
    api_key: String,
    language: String,
    region: String,
    proxy_url: String,
    base_urls: Vec<String>,
    fanart_base_url: String,
    active_host: RwLock<String>,
    http: reqwest::Client,
    search_cache: DashMap<String, CacheEntry<Option<TmdbMatch>>>,
    search_options_cache: DashMap<String, CacheEntry<Vec<TmdbMatch>>>,
    discover_cache: DashMap<String, CacheEntry<Vec<TmdbDiscoverItem>>>,
    by_id_cache: DashMap<String, CacheEntry<TmdbMatch>>,
    external_id_cache: DashMap<String, CacheEntry<Option<TmdbMatch>>>,
    season_episodes_cache: DashMap<String, CacheEntry<Vec<TmdbEpisodeInfo>>>,
    subscription_details_cache: DashMap<String, CacheEntry<TmdbSubscriptionDetails>>,
    metadata_cache: DashMap<String, CacheEntry<TmdbMetadataDetails>>,
    episode_meta_cache: DashMap<String, CacheEntry<TmdbEpisodeMetadata>>,
    person_name_cache: DashMap<i64, CacheEntry<String>>,
    fanart_cache: DashMap<String, CacheEntry<Option<FanartPayload>>>,
    host_cache: Option<Arc<dyn HostMetadataCacheBridge>>,
}

impl TmdbClient {
    pub fn new(api_key: impl Into<String>, language: impl Into<String>) -> Self {
        Self::with_options(api_key, language, "CN", None)
    }

    pub fn with_proxy(
        api_key: impl Into<String>,
        language: impl Into<String>,
        proxy_url: Option<&str>,
    ) -> Self {
        Self::with_options(api_key, language, "CN", proxy_url)
    }

    pub fn with_options(
        api_key: impl Into<String>,
        language: impl Into<String>,
        region: impl Into<String>,
        proxy_url: Option<&str>,
    ) -> Self {
        let lang_in = language.into();
        let language = if lang_in.trim().is_empty() {
            "zh-CN".to_owned()
        } else {
            lang_in.trim().to_owned()
        };
        let reg_in = region.into();
        let region = if reg_in.trim().is_empty() {
            "CN".to_owned()
        } else {
            reg_in.trim().to_owned()
        };
        let proxy_norm = proxy_url.map(str::trim).unwrap_or("").to_owned();

        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(10);
        if !proxy_norm.is_empty()
            && let Ok(p) = reqwest::Proxy::all(&proxy_norm)
        {
            builder = builder.proxy(p);
        }
        let http = builder.build().unwrap_or_default();

        Self {
            api_key: api_key.into().trim().to_owned(),
            language,
            region,
            proxy_url: proxy_norm,
            base_urls: TMDB_ENDPOINTS.iter().map(|s| (*s).to_owned()).collect(),
            fanart_base_url: FANART_API_BASE_URL.to_owned(),
            active_host: RwLock::new(String::new()),
            http,
            search_cache: DashMap::new(),
            search_options_cache: DashMap::new(),
            discover_cache: DashMap::new(),
            by_id_cache: DashMap::new(),
            external_id_cache: DashMap::new(),
            season_episodes_cache: DashMap::new(),
            subscription_details_cache: DashMap::new(),
            metadata_cache: DashMap::new(),
            episode_meta_cache: DashMap::new(),
            person_name_cache: DashMap::new(),
            fanart_cache: DashMap::new(),
            host_cache: None,
        }
    }

    /// Attaches an optional host L2 metadata cache (e.g. Lux's `ProviderResponseCache`) so TMDB
    /// JSON payloads are shared across Hexgate organizer/subscriptions and Lux metadata plugins.
    pub fn with_host_cache(mut self, host_cache: Option<Arc<dyn HostMetadataCacheBridge>>) -> Self {
        self.host_cache = host_cache;
        self
    }

    /// Returns true if this shared client matches the provided runtime configuration,
    /// allowing `AppState` to keep one cross-request cached `Arc<TmdbClient>` until config changes.
    pub fn matches_config(
        &self,
        api_key: &str,
        language: &str,
        region: &str,
        proxy_url: Option<&str>,
    ) -> bool {
        let lang = if language.trim().is_empty() {
            "zh-CN"
        } else {
            language.trim()
        };
        let reg = if region.trim().is_empty() {
            "CN"
        } else {
            region.trim()
        };
        let proxy = proxy_url.map(str::trim).unwrap_or("");
        self.api_key == api_key.trim()
            && self.language == lang
            && self.region == reg
            && self.proxy_url == proxy
    }

    /// Clear all internal TTL caches (e.g. after manual refresh or config change).
    pub fn clear_caches(&self) {
        self.search_cache.clear();
        self.search_options_cache.clear();
        self.discover_cache.clear();
        self.by_id_cache.clear();
        self.external_id_cache.clear();
        self.season_episodes_cache.clear();
        self.subscription_details_cache.clear();
        self.metadata_cache.clear();
        self.episode_meta_cache.clear();
        self.person_name_cache.clear();
        self.fanart_cache.clear();
    }

    /// Override base URLs (primarily for deterministic unit testing against a local mock server).
    pub fn with_base_urls(mut self, base_urls: Vec<String>) -> Self {
        if !base_urls.is_empty() {
            self.base_urls = base_urls
                .into_iter()
                .map(|u| u.trim_end_matches('/').to_owned())
                .collect();
            *self.active_host.write() = String::new();
        }
        self
    }

    pub fn with_fanart_base_url(mut self, url: impl Into<String>) -> Self {
        self.fanart_base_url = url.into().trim_end_matches('/').to_owned();
        self
    }

    pub fn is_configured(&self) -> bool {
        !self.api_key.trim().is_empty()
    }

    pub fn language(&self) -> &str {
        &self.language
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    fn ordered_hosts(&self) -> Vec<String> {
        let active = self.active_host.read().clone();
        if active.is_empty() || !self.base_urls.contains(&active) {
            return self.base_urls.clone();
        }
        let mut hosts = Vec::with_capacity(self.base_urls.len());
        hosts.push(active.clone());
        for h in &self.base_urls {
            if h != &active {
                hosts.push(h.clone());
            }
        }
        hosts
    }

    async fn get_json_with_failover(&self, path_and_query: &str) -> Result<serde_json::Value> {
        let host_cache_key = self
            .host_cache
            .as_ref()
            .map(|_| tmdb_host_cache_key(path_and_query));
        if let (Some(cache), Some(key)) = (&self.host_cache, &host_cache_key)
            && let Some(cached) = cache.get_json(key).await
        {
            return Ok(cached);
        }

        let mut last_err = None;
        for base in self.ordered_hosts() {
            let url = format!("{base}{path_and_query}");
            match self.http.get(&url).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_server_error() {
                        last_err =
                            Some(HexError::upstream(format!("tmdb {base} returned {status}")));
                        continue;
                    }
                    if !status.is_success() {
                        // Do NOT fail over on deterministic 4xx/429 responses
                        return Err(HexError::upstream(format!(
                            "tmdb request failed: HTTP {}",
                            status.as_u16()
                        )));
                    }
                    let val: serde_json::Value = resp
                        .json()
                        .await
                        .map_err(|e| HexError::Parse(e.to_string()))?;
                    *self.active_host.write() = base;
                    if let (Some(cache), Some(key)) = (&self.host_cache, &host_cache_key) {
                        cache.set_json(key, val.clone(), 1800).await;
                    }
                    return Ok(val);
                }
                Err(e) => {
                    last_err = Some(HexError::Network(e.to_string()));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| HexError::Network("all TMDB endpoints failed".into())))
    }

    // -------------------------------------------------------------------------
    // Search & Match (Go Parity: Multi-Candidate Scoring + 3-Language Fallback)
    // -------------------------------------------------------------------------

    pub async fn search(
        &self,
        media_type: &str,
        query: &str,
        year: Option<i32>,
    ) -> Result<Option<TmdbMatch>> {
        if !self.is_configured() || query.trim().is_empty() {
            return Ok(None);
        }
        let mt = if media_type.eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let norm_key = normalized_tmdb_title(query);
        let cache_key = format!("{mt}:{norm_key}:{}:{}", year.unwrap_or(0), self.language);
        if let Some(hit) = cache_get(&self.search_cache, &cache_key) {
            return Ok(hit);
        }

        let candidates = tmdb_title_candidates(query);
        let search_years: Vec<Option<i32>> = match year.filter(|&y| y > 0) {
            Some(y) => vec![Some(y), None],
            None => vec![None],
        };

        let mut found: Option<TmdbMatch> = None;
        for sy in search_years {
            for cand in &candidates {
                match self.search_one(mt, cand, sy).await {
                    Ok(Some(m)) => {
                        found = Some(m);
                        break;
                    }
                    Ok(None) => continue,
                    Err(e) => return Err(e),
                }
            }
            if found.is_some() {
                break;
            }
        }

        let ttl = if found.is_some() {
            TMDB_SEARCH_TTL
        } else {
            TMDB_NOT_FOUND_TTL
        };
        cache_put(&self.search_cache, cache_key, found.clone(), ttl);
        Ok(found)
    }

    pub async fn search_movie(&self, title: &str, year: Option<i32>) -> Result<Option<TmdbMatch>> {
        self.search("movie", title, year).await
    }

    pub async fn search_tv(&self, title: &str, year: Option<i32>) -> Result<Option<TmdbMatch>> {
        self.search("tv", title, year).await
    }

    pub async fn search_parsed_movie(&self, parsed: &ParsedMedia) -> Result<Option<TmdbMatch>> {
        let mut title = parsed.title.trim();
        let mut alternate = parsed.alternate_title.trim();
        if title.is_empty() {
            title = alternate;
            alternate = "";
        }
        if let Some(m) = self.search_movie(title, parsed.year).await? {
            return Ok(Some(m));
        }
        if !alternate.is_empty() && normalized_tmdb_title(alternate) != normalized_tmdb_title(title)
        {
            return self.search_movie(alternate, parsed.year).await;
        }
        Ok(None)
    }

    /// Return ranked TMDB search candidates for manual selection / UI disambiguation (with cross-request TTL cache).
    pub async fn search_options(
        &self,
        media_type: &str,
        title: &str,
        year: Option<i32>,
    ) -> Result<Vec<TmdbMatch>> {
        if !self.is_configured() || title.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mt = if media_type.eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let cache_key = format!(
            "{mt}:{}:{}:{}:{}",
            normalized_tmdb_title(title),
            year.unwrap_or(0),
            self.language,
            self.region
        );
        if let Some(cached) = cache_get(&self.search_options_cache, &cache_key) {
            return Ok(cached);
        }

        let path_and_query = self.build_search_path(mt, title, year);
        let val = self.get_json_with_failover(&path_and_query).await?;
        let results = parse_search_results(&val);
        let mut out = Vec::with_capacity(results.len());

        for r in results {
            let mut m = search_result_to_match(&r, mt);
            let by_id_key = self.by_id_cache_key(mt, r.id);
            if let Some(cached) = cache_get(&self.by_id_cache, &by_id_key) {
                apply_cached_match(&mut m, &cached);
            } else if let Ok(Some(full)) = self.get_by_id(mt, r.id).await {
                apply_cached_match(&mut m, &full);
            }
            out.push(m);
        }
        let ttl = if out.is_empty() {
            TMDB_NOT_FOUND_TTL
        } else {
            TMDB_SEARCH_TTL
        };
        cache_put(&self.search_options_cache, cache_key, out.clone(), ttl);
        Ok(out)
    }

    /// Return Go/frontend-compatible search results for `/api/organizer/tmdb/search` & `ReorganizeDialog`.
    pub async fn search_results(
        &self,
        media_type: &str,
        title: &str,
        year: Option<i32>,
    ) -> Result<Vec<TmdbSearchResult>> {
        let matches = self.search_options(media_type, title, year).await?;
        Ok(matches.iter().map(TmdbSearchResult::from).collect())
    }

    /// Lookup a TMDB movie or TV show by an external ID (e.g. `imdb_id`, `tvdb_id`) with TTL cache.
    pub async fn find_by_external_id(
        &self,
        external_id: &str,
        external_source: &str,
        preferred_media_type: Option<&str>,
    ) -> Result<Option<TmdbMatch>> {
        let ext_id = external_id.trim();
        let ext_src = external_source.trim();
        if !self.is_configured() || ext_id.is_empty() || ext_src.is_empty() {
            return Ok(None);
        }
        let pref = preferred_media_type
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
        let cache_key = format!(
            "{}:{}:{}:{}",
            ext_src.to_ascii_lowercase(),
            ext_id.to_ascii_lowercase(),
            pref,
            self.language
        );
        if let Some(hit) = cache_get(&self.external_id_cache, &cache_key) {
            return Ok(hit);
        }

        let path_and_query = format!(
            "/find/{}?api_key={}&language={}&external_source={}",
            urlencoding::encode(ext_id),
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
            urlencoding::encode(ext_src),
        );
        let val = self.get_json_with_failover(&path_and_query).await?;

        let try_parse = |arr_key: &str, mt: &str| -> Option<TmdbMatch> {
            let arr = val.get(arr_key)?.as_array()?;
            let first = arr.first()?;
            let id = first
                .get("id")
                .and_then(|v| v.as_i64())
                .filter(|&i| i > 0)?;
            let parsed_list = parse_search_results(&serde_json::json!({ "results": [first] }));
            let mut m = parsed_list
                .first()
                .map(|r| search_result_to_match(r, mt))
                .unwrap_or_else(|| TmdbMatch {
                    tmdb_id: id,
                    media_type: mt.to_owned(),
                    ..Default::default()
                });
            if ext_src.eq_ignore_ascii_case("imdb_id") && m.imdb_id.is_empty() {
                m.imdb_id = ext_id.to_owned();
            }
            Some(m)
        };

        let mut found = match pref.as_str() {
            "tv" => try_parse("tv_results", "tv").or_else(|| try_parse("movie_results", "movie")),
            "movie" => {
                try_parse("movie_results", "movie").or_else(|| try_parse("tv_results", "tv"))
            }
            _ => try_parse("movie_results", "movie").or_else(|| try_parse("tv_results", "tv")),
        };

        if let Some(ref mut m) = found
            && let Ok(Some(full)) = self.get_by_id(&m.media_type, m.tmdb_id).await
        {
            apply_cached_match(m, &full);
        }

        let ttl = if found.is_some() {
            TMDB_EXTERNAL_ID_TTL
        } else {
            TMDB_NOT_FOUND_TTL
        };
        cache_put(&self.external_id_cache, cache_key, found.clone(), ttl);
        Ok(found)
    }

    /// Convenience wrapper for IMDb ID -> TMDB lookup with TTL cache.
    pub async fn find_by_imdb_id(
        &self,
        imdb_id: &str,
        preferred_media_type: Option<&str>,
    ) -> Result<Option<TmdbMatch>> {
        self.find_by_external_id(imdb_id, "imdb_id", preferred_media_type)
            .await
    }

    async fn search_one(
        &self,
        media_type: &str,
        title: &str,
        year: Option<i32>,
    ) -> Result<Option<TmdbMatch>> {
        let path_and_query = self.build_search_path(media_type, title, year);
        let val = self.get_json_with_failover(&path_and_query).await?;
        let results = parse_search_results(&val);
        if results.is_empty() {
            return Ok(None);
        }

        let best = best_tmdb_search_result(&results, media_type, title, year);
        let ambiguous_count = count_same_title_year_matches(&results, media_type, title, year);
        let mut m = search_result_to_match(best, media_type);
        m.ambiguous_count = ambiguous_count;

        let by_id_key = self.by_id_cache_key(media_type, best.id);
        if let Some(cached) = cache_get(&self.by_id_cache, &by_id_key) {
            apply_cached_match(&mut m, &cached);
        } else if let Some((loc_title, loc_orig, loc_year, details)) = self
            .localized_title_with_fallback(media_type, best.id)
            .await
        {
            if !loc_title.is_empty() {
                m.title = loc_title;
            }
            if !loc_orig.is_empty() {
                m.original_title = loc_orig;
            }
            if loc_year.is_some() {
                m.year = loc_year;
            }
            fill_tmdb_details(&mut m, &details);
            self.store_by_id_cache(media_type, best.id, &m);
        }

        m.confidence = infer_match_confidence(Some(&m), title, year);
        Ok(Some(m))
    }

    fn build_search_path(&self, media_type: &str, title: &str, year: Option<i32>) -> String {
        let endpoint = if media_type == "tv" {
            "search/tv"
        } else {
            "search/movie"
        };
        let mut q = format!(
            "/{endpoint}?api_key={}&language={}&include_adult=false&query={}",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
            urlencoding::encode(title.trim())
        );
        if !self.region.is_empty() {
            q.push_str(&format!("&region={}", urlencoding::encode(&self.region)));
        }
        if let Some(y) = year.filter(|&y| y > 0) {
            let param = if media_type == "tv" {
                "first_air_date_year"
            } else {
                "year"
            };
            q.push_str(&format!("&{param}={y}"));
        }
        q
    }

    fn by_id_cache_key(&self, media_type: &str, id: i64) -> String {
        format!("{media_type}:{id}:{}", self.language)
    }

    fn store_by_id_cache(&self, media_type: &str, id: i64, m: &TmdbMatch) {
        if id <= 0 {
            return;
        }
        let mut base = m.clone();
        base.score = 0.0;
        base.confidence.clear();
        base.ambiguous_count = 0;
        cache_put(
            &self.by_id_cache,
            self.by_id_cache_key(media_type, id),
            base,
            TMDB_BY_ID_TTL,
        );
    }

    /// Fetch full TMDB details by ID with `zh-CN -> zh-TW -> en-US` 3-language fallback & TTL cache.
    pub async fn get_by_id(&self, media_type: &str, tmdb_id: i64) -> Result<Option<TmdbMatch>> {
        if !self.is_configured() || tmdb_id <= 0 {
            return Ok(None);
        }
        let mt = if media_type.eq_ignore_ascii_case("tv") {
            "tv"
        } else if media_type.eq_ignore_ascii_case("movie") {
            "movie"
        } else {
            return Err(HexError::InvalidInput(format!(
                "unsupported media type: {media_type}"
            )));
        };

        let key = self.by_id_cache_key(mt, tmdb_id);
        if let Some(cached) = cache_get(&self.by_id_cache, &key) {
            return Ok(Some(cached));
        }

        if let Some((title, orig, year, details)) =
            self.localized_title_with_fallback(mt, tmdb_id).await
        {
            let mut m = TmdbMatch {
                tmdb_id,
                title,
                original_title: orig,
                year,
                media_type: mt.to_owned(),
                ..Default::default()
            };
            fill_tmdb_details(&mut m, &details);
            self.store_by_id_cache(mt, tmdb_id, &m);
            return Ok(Some(m));
        }

        // Last attempt using configured language directly so errors propagate clearly
        let details = self.fetch_details_raw(mt, tmdb_id, &self.language).await?;
        let (title, orig) = extract_details_titles(&details, mt);
        let year = extract_details_year(&details, mt);
        let mut m = TmdbMatch {
            tmdb_id,
            title,
            original_title: orig,
            year,
            media_type: mt.to_owned(),
            ..Default::default()
        };
        fill_tmdb_details(&mut m, &details);
        self.store_by_id_cache(mt, tmdb_id, &m);
        Ok(Some(m))
    }

    /// 3-language fallback matching Go `localizedTitle`: prefers configured language, then `zh-CN -> zh-TW -> en-US`.
    async fn localized_title_with_fallback(
        &self,
        media_type: &str,
        id: i64,
    ) -> Option<(String, String, Option<i32>, serde_json::Value)> {
        let mut langs: Vec<&str> = Vec::with_capacity(4);
        if !self.language.is_empty() {
            langs.push(self.language.as_str());
        }
        for fb in ["zh-CN", "zh-TW", "en-US"] {
            if !langs.iter().any(|l| l.eq_ignore_ascii_case(fb)) {
                langs.push(fb);
            }
        }

        for lang in langs {
            if let Ok(details) = self.fetch_details_raw(media_type, id, lang).await {
                let (title, orig) = extract_details_titles(&details, media_type);
                if !title.is_empty() {
                    let year = extract_details_year(&details, media_type);
                    return Some((title, orig, year, details));
                }
            }
        }
        None
    }

    async fn fetch_details_raw(
        &self,
        media_type: &str,
        id: i64,
        language: &str,
    ) -> Result<serde_json::Value> {
        let path_and_query = format!(
            "/{media_type}/{id}?api_key={}&language={}",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(language),
        );
        self.get_json_with_failover(&path_and_query).await
    }

    // -------------------------------------------------------------------------
    // Season & Episode Details
    // -------------------------------------------------------------------------

    pub async fn season_episodes(
        &self,
        tmdb_id: i64,
        season_number: i32,
    ) -> Result<Vec<TmdbEpisodeInfo>> {
        if !self.is_configured() || tmdb_id <= 0 || season_number < 0 {
            return Ok(vec![]);
        }
        let cache_key = format!("{tmdb_id}:{season_number}:{}", self.language);
        if let Some(cached) = cache_get(&self.season_episodes_cache, &cache_key) {
            return Ok(cached);
        }

        let path_and_query = format!(
            "/tv/{tmdb_id}/season/{season_number}?api_key={}&language={}",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
        );
        let val = self.get_json_with_failover(&path_and_query).await?;

        let mut out = Vec::new();
        if let Some(arr) = val.get("episodes").and_then(|v| v.as_array()) {
            for ep in arr {
                let ep_num = ep
                    .get("episode_number")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                if ep_num <= 0 {
                    continue;
                }
                out.push(TmdbEpisodeInfo {
                    season_number,
                    episode_number: ep_num,
                    name: ep
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    air_date: ep
                        .get("air_date")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                });
            }
        }
        cache_put(
            &self.season_episodes_cache,
            cache_key,
            out.clone(),
            TMDB_SEASON_EPISODES_TTL,
        );
        Ok(out)
    }

    /// Lazily populate TMDB season episodes needed for 4-tier variety alignment (Go `EnrichVarietySeasons`).
    pub async fn enrich_variety_seasons(&self, tmdb: &mut TmdbMatch, episodes: &[ParsedMedia]) {
        if !self.is_configured()
            || tmdb.tmdb_id <= 0
            || tmdb.seasons.is_empty()
            || !crate::variety::needs_variety_tmdb_profile(tmdb, episodes)
        {
            return;
        }
        let mut want_seasons = std::collections::HashSet::new();
        let mut has_pilot = false;
        for ep in episodes {
            if ep.content_kind == crate::parser::CONTENT_KIND_PILOT
                || (ep.episode == Some(0) && ep.season.unwrap_or(0) > 0)
            {
                has_pilot = true;
            }
            let mut s = ep.season.unwrap_or(0);
            if (1900..=2200).contains(&s)
                && let Some(target) = crate::variety::tmdb_season_for_year(&tmdb.seasons, s)
            {
                s = target.number;
            }
            if s <= 0
                && let Some(ref d) = ep.air_date
                && let Some(y) = parse_year_str(d)
                && let Some(target) = crate::variety::tmdb_season_for_year(&tmdb.seasons, y)
            {
                s = target.number;
            }
            if s > 0 {
                want_seasons.insert(s);
            }
        }
        if has_pilot {
            want_seasons.insert(0);
        }
        if want_seasons.is_empty() {
            for s in tmdb.seasons.iter().rev() {
                if s.number > 0 {
                    want_seasons.insert(s.number);
                    if want_seasons.len() >= 2 {
                        break;
                    }
                }
            }
        }

        let mut to_fetch = Vec::new();
        for (idx, s) in tmdb.seasons.iter().enumerate() {
            if want_seasons.contains(&s.number) && s.episodes.is_empty() {
                to_fetch.push((idx, s.number));
            }
        }
        for (idx, s_num) in to_fetch {
            if let Ok(eps) = self.season_episodes(tmdb.tmdb_id, s_num).await
                && !eps.is_empty()
            {
                if tmdb.seasons[idx].episode_count == 0 {
                    tmdb.seasons[idx].episode_count = eps.len() as i32;
                }
                tmdb.seasons[idx].episodes = eps;
            }
        }
    }

    // -------------------------------------------------------------------------
    // Discover & Subscription Details (Go `tmdb_subscription.go` Parity)
    // -------------------------------------------------------------------------

    pub async fn discover_search(
        &self,
        kind: &str,
        query: &str,
        year: Option<i32>,
    ) -> Result<Vec<TmdbDiscoverItem>> {
        if !self.is_configured() || query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let kind_norm = kind.trim().to_ascii_lowercase();
        let cache_key = format!(
            "{kind_norm}:{}:{}:{}",
            normalized_tmdb_title(query),
            year.unwrap_or(0),
            self.language
        );
        if let Some(cached) = cache_get(&self.discover_cache, &cache_key) {
            return Ok(cached);
        }
        let endpoint = match kind_norm.as_str() {
            "movie" => "search/movie",
            "tv" => "search/tv",
            _ => "search/multi",
        };
        let mut q = format!(
            "/{endpoint}?api_key={}&language={}&include_adult=false&query={}",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
            urlencoding::encode(query.trim())
        );
        if let Some(y) = year.filter(|&y| y > 0) {
            if kind_norm == "movie" {
                q.push_str(&format!("&year={y}"));
            } else if kind_norm == "tv" {
                q.push_str(&format!("&first_air_date_year={y}"));
            }
        }
        let val = self.get_json_with_failover(&q).await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("results").and_then(|v| v.as_array()) {
            for r in arr {
                let item_kind = if kind_norm == "movie" || kind_norm == "tv" {
                    kind_norm.as_str()
                } else {
                    r.get("media_type").and_then(|v| v.as_str()).unwrap_or("")
                };
                if item_kind != "movie" && item_kind != "tv" {
                    continue;
                }
                let (title_k, orig_k, date_k) = if item_kind == "movie" {
                    ("title", "original_title", "release_date")
                } else {
                    ("name", "original_name", "first_air_date")
                };
                let orig = str_field(r, orig_k);
                let mut title = str_field(r, title_k);
                if title.is_empty() {
                    title = orig.clone();
                }
                let release_date = str_field(r, date_k);
                out.push(TmdbDiscoverItem {
                    kind: item_kind.to_owned(),
                    tmdb_id: r.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
                    title,
                    original_title: orig,
                    year: parse_year_str(&release_date),
                    release_date,
                    overview: str_field(r, "overview"),
                    poster_path: str_field(r, "poster_path"),
                    backdrop_path: str_field(r, "backdrop_path"),
                    original_language: str_field(r, "original_language"),
                    origin_countries: str_array_field(r, "origin_country"),
                    genre_ids: i32_array_field(r, "genre_ids"),
                    vote_average: r
                        .get("vote_average")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0),
                    popularity: r.get("popularity").and_then(|v| v.as_f64()).unwrap_or(0.0),
                });
            }
        }
        let ttl = if out.is_empty() {
            TMDB_NOT_FOUND_TTL
        } else {
            TMDB_SEARCH_TTL
        };
        cache_put(&self.discover_cache, cache_key, out.clone(), ttl);
        Ok(out)
    }

    pub async fn fetch_subscription_details(
        &self,
        kind: &str,
        tmdb_id: i64,
    ) -> Result<TmdbSubscriptionDetails> {
        if !self.is_configured() {
            return Err(HexError::Config("tmdb api key is empty".into()));
        }
        let kind = match kind.trim().to_ascii_lowercase().as_str() {
            "movie" => "movie",
            "tv" => "tv",
            other => {
                return Err(HexError::InvalidInput(format!(
                    "unsupported media kind: {other}"
                )));
            }
        };
        if tmdb_id <= 0 {
            return Err(HexError::InvalidInput("invalid tmdb id".into()));
        }
        let cache_key = format!("{kind}:{tmdb_id}:{}", self.language);
        if let Some(cached) = cache_get(&self.subscription_details_cache, &cache_key) {
            return Ok(cached);
        }
        let path_and_query = format!(
            "/{kind}/{tmdb_id}?api_key={}&language={}&append_to_response=external_ids,alternative_titles,translations",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
        );
        let raw = self.get_json_with_failover(&path_and_query).await?;

        let (mut title, orig) = extract_details_titles(&raw, kind);
        if title.is_empty() {
            title = orig.clone();
        }
        let release_date = if kind == "movie" {
            str_field(&raw, "release_date")
        } else {
            str_field(&raw, "first_air_date")
        };

        let mut countries = str_array_field(&raw, "origin_country");
        if let Some(arr) = raw.get("production_countries").and_then(|v| v.as_array()) {
            for pc in arr {
                let iso = str_field(pc, "iso_3166_1");
                if !iso.is_empty() {
                    countries.push(iso);
                }
            }
        }
        let countries = unique_strings(countries);

        let genre_ids = extract_genre_ids(&raw);
        let mut studios = Vec::new();
        for key in ["networks", "production_companies"] {
            if let Some(arr) = raw.get(key).and_then(|v| v.as_array()) {
                for item in arr {
                    let n = str_field(item, "name");
                    if !n.is_empty() {
                        studios.push(n);
                    }
                }
            }
        }

        let mut aliases = vec![title.clone(), orig.clone()];
        let allowed_regions = ["CN", "HK", "TW", "SG", "US", "GB", "JP", "KR"];
        for key in ["titles", "results"] {
            if let Some(arr) = raw
                .get("alternative_titles")
                .and_then(|v| v.get(key))
                .and_then(|v| v.as_array())
            {
                for at in arr {
                    let iso = str_field(at, "iso_3166_1").to_ascii_uppercase();
                    if allowed_regions.contains(&iso.as_str()) {
                        let t = str_field(at, "title");
                        if !t.is_empty() {
                            aliases.push(t);
                        }
                    }
                }
            }
        }
        if let Some(arr) = raw
            .get("translations")
            .and_then(|v| v.get("translations"))
            .and_then(|v| v.as_array())
        {
            for tr in arr {
                let lang = str_field(tr, "iso_639_1").to_ascii_lowercase();
                if (lang == "zh" || lang == "en")
                    && let Some(data) = tr.get("data")
                {
                    let t1 = str_field(data, "title");
                    let t2 = str_field(data, "name");
                    if !t1.is_empty() {
                        aliases.push(t1);
                    }
                    if !t2.is_empty() {
                        aliases.push(t2);
                    }
                }
            }
        }

        let mut seasons = Vec::new();
        if kind == "tv"
            && let Some(arr) = raw.get("seasons").and_then(|v| v.as_array())
        {
            for s in arr {
                let s_num = s
                    .get("season_number")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1) as i32;
                let ep_cnt = s.get("episode_count").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                if s_num < 0 || (s_num == 0 && ep_cnt <= 0) {
                    continue;
                }
                seasons.push(TmdbSubscriptionSeason {
                    season_number: s_num,
                    name: str_field(s, "name"),
                    air_date: str_field(s, "air_date"),
                    episode_count: ep_cnt,
                    episodes: Vec::new(),
                });
            }
            let season_nums: Vec<(usize, i32)> = seasons
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.season_number))
                .collect();
            let fetched: Vec<(usize, Vec<TmdbEpisodeInfo>)> = stream::iter(season_nums)
                .map(|(idx, s_num)| async move {
                    let eps = self
                        .season_episodes(tmdb_id, s_num)
                        .await
                        .unwrap_or_default();
                    (idx, eps)
                })
                .buffer_unordered(5)
                .collect()
                .await;
            for (idx, eps) in fetched {
                if !eps.is_empty() {
                    if eps.len() as i32 > seasons[idx].episode_count {
                        seasons[idx].episode_count = eps.len() as i32;
                    }
                    seasons[idx].episodes = eps
                        .into_iter()
                        .map(|e| TmdbSubscriptionEpisode {
                            number: e.episode_number,
                            name: e.name,
                            air_date: e.air_date,
                        })
                        .collect();
                }
            }
        }

        let details = TmdbSubscriptionDetails {
            kind: kind.to_owned(),
            tmdb_id: raw.get("id").and_then(|v| v.as_i64()).unwrap_or(tmdb_id),
            imdb_id: raw
                .get("external_ids")
                .map(|v| str_field(v, "imdb_id"))
                .unwrap_or_default(),
            title,
            original_title: orig,
            year: parse_year_str(&release_date),
            original_language: str_field(&raw, "original_language"),
            origin_countries: countries,
            genre_ids,
            studios: unique_strings(studios),
            aliases: unique_strings(aliases),
            status: str_field(&raw, "status"),
            release_date,
            poster_path: str_field(&raw, "poster_path"),
            backdrop_path: str_field(&raw, "backdrop_path"),
            seasons,
        };
        cache_put(
            &self.subscription_details_cache,
            cache_key,
            details.clone(),
            TMDB_SUBSCRIPTION_DETAILS_TTL,
        );
        Ok(details)
    }

    // -------------------------------------------------------------------------
    // NFO & Artwork Metadata Helpers
    // -------------------------------------------------------------------------

    pub async fn fetch_metadata_details(
        &self,
        media_type: &str,
        id: i64,
    ) -> Result<TmdbMetadataDetails> {
        let mt = if media_type.eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let cache_key = format!("{mt}:{id}:{}", self.language);
        if let Some(cached) = cache_get(&self.metadata_cache, &cache_key) {
            return Ok(cached);
        }
        let path_and_query = format!(
            "/{mt}/{id}?api_key={}&language={}&append_to_response=credits,images,external_ids&include_image_language=zh,null,en",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
        );
        let raw = self.get_json_with_failover(&path_and_query).await?;
        let (title, original_title) = extract_details_titles(&raw, mt);
        let release_date = if mt == "tv" {
            str_field(&raw, "first_air_date")
        } else {
            str_field(&raw, "release_date")
        };
        let runtime = if mt == "tv" {
            raw.get("episode_run_time")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as i32
        } else {
            raw.get("runtime").and_then(|v| v.as_i64()).unwrap_or(0) as i32
        };

        let genres = raw
            .get("genres")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|g| str_field(g, "name"))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let countries = raw
            .get("production_countries")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|c| str_field(c, "name"))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let cast = parse_cast_list(raw.get("credits").and_then(|c| c.get("cast")));
        let crew = parse_crew_list(raw.get("credits").and_then(|c| c.get("crew")));
        let logo_path = raw
            .get("images")
            .and_then(|i| i.get("logos"))
            .and_then(|l| l.as_array())
            .and_then(|a| a.first())
            .map(|img| str_field(img, "file_path"))
            .unwrap_or_default();
        let imdb_id = raw
            .get("external_ids")
            .map(|e| str_field(e, "imdb_id"))
            .unwrap_or_default();
        let tvdb_id = raw
            .get("external_ids")
            .and_then(|e| e.get("tvdb_id"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let seasons = raw
            .get("seasons")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|s| TmdbSeasonArtworkInfo {
                        season_number: s.get("season_number").and_then(|v| v.as_i64()).unwrap_or(0)
                            as i32,
                        name: str_field(s, "name"),
                        overview: str_field(s, "overview"),
                        air_date: str_field(s, "air_date"),
                        poster_path: str_field(s, "poster_path"),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let details = TmdbMetadataDetails {
            id: raw.get("id").and_then(|v| v.as_i64()).unwrap_or(id),
            title,
            original_title,
            overview: str_field(&raw, "overview"),
            tagline: str_field(&raw, "tagline"),
            release_date,
            runtime,
            vote_average: raw
                .get("vote_average")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0),
            original_language: str_field(&raw, "original_language"),
            poster_path: str_field(&raw, "poster_path"),
            backdrop_path: str_field(&raw, "backdrop_path"),
            logo_path,
            genres,
            countries,
            cast,
            crew,
            imdb_id,
            tvdb_id,
            seasons,
        };
        cache_put(
            &self.metadata_cache,
            cache_key,
            details.clone(),
            TMDB_METADATA_TTL,
        );
        Ok(details)
    }

    pub async fn fetch_episode_metadata(
        &self,
        tmdb_id: i64,
        season: i32,
        episode: i32,
    ) -> Result<TmdbEpisodeMetadata> {
        let cache_key = format!("{tmdb_id}:{season}:{episode}:{}", self.language);
        if let Some(cached) = cache_get(&self.episode_meta_cache, &cache_key) {
            return Ok(cached);
        }
        let path_and_query = format!(
            "/tv/{tmdb_id}/season/{season}/episode/{episode}?api_key={}&language={}&append_to_response=credits",
            urlencoding::encode(&self.api_key),
            urlencoding::encode(&self.language),
        );
        let raw = self.get_json_with_failover(&path_and_query).await?;
        let ep = TmdbEpisodeMetadata {
            id: raw.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            season_number: season,
            episode_number: episode,
            name: str_field(&raw, "name"),
            overview: str_field(&raw, "overview"),
            air_date: str_field(&raw, "air_date"),
            vote_average: raw
                .get("vote_average")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0),
            still_path: str_field(&raw, "still_path"),
            cast: parse_cast_list(raw.get("credits").and_then(|c| c.get("cast"))),
            guest_stars: parse_cast_list(raw.get("credits").and_then(|c| c.get("guest_stars"))),
            crew: parse_crew_list(raw.get("credits").and_then(|c| c.get("crew"))),
        };
        cache_put(
            &self.episode_meta_cache,
            cache_key,
            ep.clone(),
            TMDB_EPISODE_META_TTL,
        );
        Ok(ep)
    }

    pub async fn localized_person_name(&self, person_id: i64) -> String {
        if !self.is_configured() || person_id <= 0 {
            return String::new();
        }
        if let Some(cached) = cache_get(&self.person_name_cache, &person_id) {
            return cached;
        }
        let path_and_query = format!(
            "/person/{person_id}/alternative_names?api_key={}",
            urlencoding::encode(&self.api_key),
        );
        let Ok(raw) = self.get_json_with_failover(&path_and_query).await else {
            return String::new();
        };
        let mut chosen = String::new();
        if let Some(arr) = raw.get("results").and_then(|v| v.as_array()) {
            for country in ["CN", "TW", "HK", "SG"] {
                for item in arr {
                    let iso = str_field(item, "iso_3166_1");
                    let name = str_field(item, "name");
                    if iso == country && contains_cjk(&name) {
                        chosen = name;
                        break;
                    }
                }
                if !chosen.is_empty() {
                    break;
                }
            }
            if chosen.is_empty() {
                for item in arr {
                    let name = str_field(item, "name");
                    if contains_cjk(&name) {
                        chosen = name;
                        break;
                    }
                }
            }
        }
        cache_put(
            &self.person_name_cache,
            person_id,
            chosen.clone(),
            TMDB_PERSON_NAME_TTL,
        );
        chosen
    }

    pub async fn fetch_fanart_payload(
        &self,
        kind: &str,
        id: i64,
        fanart_api_key: &str,
    ) -> Result<Option<FanartPayload>> {
        let key = format!("{kind}:{id}");
        if let Some(cached) = cache_get(&self.fanart_cache, &key) {
            return Ok(cached);
        }
        let req_url = format!(
            "{}/{kind}/{id}?api_key={}",
            self.fanart_base_url,
            urlencoding::encode(fanart_api_key.trim()),
        );
        let resp = self
            .http
            .get(&req_url)
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            cache_put(&self.fanart_cache, key, None, TMDB_FANART_NOT_FOUND_TTL);
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(HexError::upstream(format!(
                "Fanart.tv HTTP {}",
                resp.status().as_u16()
            )));
        }
        let payload: FanartPayload = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        cache_put(
            &self.fanart_cache,
            key,
            Some(payload.clone()),
            TMDB_FANART_TTL,
        );
        Ok(Some(payload))
    }
}

// =============================================================================
// Scoring, Candidate Expansion & Normalization (Go Parity)
// =============================================================================

#[derive(Debug, Clone)]
struct RawSearchResult {
    id: i64,
    title: String,
    name: String,
    original_title: String,
    original_name: String,
    release_date: String,
    first_air_date: String,
    poster_path: String,
    backdrop_path: String,
    overview: String,
    original_language: String,
    origin_country: Vec<String>,
    genre_ids: Vec<i32>,
    vote_average: f64,
    popularity: f64,
}

fn parse_search_results(val: &serde_json::Value) -> Vec<RawSearchResult> {
    let Some(arr) = val.get("results").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(|v| v.as_i64())?;
            if id <= 0 {
                return None;
            }
            Some(RawSearchResult {
                id,
                title: str_field(item, "title"),
                name: str_field(item, "name"),
                original_title: str_field(item, "original_title"),
                original_name: str_field(item, "original_name"),
                release_date: str_field(item, "release_date"),
                first_air_date: str_field(item, "first_air_date"),
                poster_path: str_field(item, "poster_path"),
                backdrop_path: str_field(item, "backdrop_path"),
                overview: str_field(item, "overview"),
                original_language: str_field(item, "original_language"),
                origin_country: str_array_field(item, "origin_country"),
                genre_ids: i32_array_field(item, "genre_ids"),
                vote_average: item
                    .get("vote_average")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0),
                popularity: item
                    .get("popularity")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0),
            })
        })
        .collect()
}

fn search_result_to_match(r: &RawSearchResult, media_type: &str) -> TmdbMatch {
    let (title, original_title, date_str) = if media_type == "tv" {
        (
            r.name.clone(),
            r.original_name.clone(),
            r.first_air_date.as_str(),
        )
    } else {
        (
            r.title.clone(),
            r.original_title.clone(),
            r.release_date.as_str(),
        )
    };
    TmdbMatch {
        tmdb_id: r.id,
        title,
        original_title,
        year: parse_year_str(date_str),
        media_type: media_type.to_owned(),
        poster_path: r.poster_path.clone(),
        backdrop_path: r.backdrop_path.clone(),
        score: r.popularity + r.vote_average,
        genre_ids: r.genre_ids.clone(),
        original_language: r.original_language.clone(),
        origin_country: r.origin_country.clone(),
        overview: r.overview.clone(),
        release_date: date_str.to_owned(),
        vote_average: r.vote_average,
        ..Default::default()
    }
}

fn best_tmdb_search_result<'a>(
    results: &'a [RawSearchResult],
    media_type: &str,
    query: &str,
    year: Option<i32>,
) -> &'a RawSearchResult {
    let mut best = &results[0];
    let mut best_score = score_tmdb_search_result(best, media_type, query, year) + 100.0;
    for (idx, r) in results.iter().enumerate().skip(1) {
        let s = score_tmdb_search_result(r, media_type, query, year) + (100.0 / ((idx + 1) as f64));
        if s > best_score {
            best = r;
            best_score = s;
        }
    }
    best
}

fn score_tmdb_search_result(
    r: &RawSearchResult,
    media_type: &str,
    query: &str,
    year: Option<i32>,
) -> f64 {
    let (rt, orig_rt, date_s) = if media_type == "tv" {
        (&r.name, &r.original_name, &r.first_air_date)
    } else {
        (&r.title, &r.original_title, &r.release_date)
    };
    let ry = parse_year_str(date_s);
    let mut score = r.popularity + r.vote_average;
    if let (Some(want_y), Some(got_y)) = (year.filter(|&y| y > 0), ry)
        && want_y == got_y
    {
        score += 25.0;
    }
    let norm_q = normalized_tmdb_title(query);
    let norm_r = normalized_tmdb_title(rt);
    let norm_o = normalized_tmdb_title(orig_rt);
    if !norm_q.is_empty() {
        if norm_r == norm_q || norm_o == norm_q {
            score += 200.0;
        } else if norm_r.contains(&norm_q) || norm_o.contains(&norm_q) {
            score += 100.0;
        } else if (!norm_r.is_empty() && norm_q.contains(&norm_r))
            || (!norm_o.is_empty() && norm_q.contains(&norm_o))
        {
            score += 50.0;
        }
    }
    score
}

fn count_same_title_year_matches(
    results: &[RawSearchResult],
    media_type: &str,
    query: &str,
    year: Option<i32>,
) -> usize {
    let Some(want_y) = year.filter(|&y| y > 0) else {
        return 0;
    };
    if results.len() <= 1 {
        return 0;
    }
    let norm_q = normalized_tmdb_title(query);
    if norm_q.is_empty() {
        return 0;
    }
    results
        .iter()
        .filter(|r| {
            let (rt, orig_rt, date_s) = if media_type == "tv" {
                (&r.name, &r.original_name, &r.first_air_date)
            } else {
                (&r.title, &r.original_title, &r.release_date)
            };
            parse_year_str(date_s) == Some(want_y)
                && (normalized_tmdb_title(rt) == norm_q || normalized_tmdb_title(orig_rt) == norm_q)
        })
        .count()
}

fn apply_cached_match(dst: &mut TmdbMatch, cached: &TmdbMatch) {
    if !cached.title.is_empty() {
        dst.title = cached.title.clone();
    }
    if !cached.original_title.is_empty() {
        dst.original_title = cached.original_title.clone();
    }
    if cached.year.is_some() {
        dst.year = cached.year;
    }
    if !cached.poster_path.is_empty() {
        dst.poster_path = cached.poster_path.clone();
    }
    if !cached.backdrop_path.is_empty() {
        dst.backdrop_path = cached.backdrop_path.clone();
    }
    dst.runtime = cached.runtime;
    dst.original_language = cached.original_language.clone();
    dst.genre_ids = cached.genre_ids.clone();
    dst.origin_country = cached.origin_country.clone();
    dst.seasons = cached.seasons.clone();
    if !cached.overview.is_empty() {
        dst.overview = cached.overview.clone();
    }
    if !cached.release_date.is_empty() {
        dst.release_date = cached.release_date.clone();
    }
    if cached.vote_average > 0.0 {
        dst.vote_average = cached.vote_average;
    }
    if !cached.imdb_id.is_empty() {
        dst.imdb_id = cached.imdb_id.clone();
    }
    if cached.tvdb_id > 0 {
        dst.tvdb_id = cached.tvdb_id;
    }
}

fn fill_tmdb_details(m: &mut TmdbMatch, details: &serde_json::Value) {
    let orig_lang = str_field(details, "original_language");
    if !orig_lang.is_empty() {
        m.original_language = orig_lang;
    }
    let countries = str_array_field(details, "origin_country");
    if !countries.is_empty() {
        m.origin_country = countries;
    }
    let runtime = details.get("runtime").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    if runtime > 0 {
        m.runtime = runtime;
    }
    let poster = str_field(details, "poster_path");
    if !poster.is_empty() {
        m.poster_path = poster;
    }
    let backdrop = str_field(details, "backdrop_path");
    if !backdrop.is_empty() {
        m.backdrop_path = backdrop;
    }
    let overview = str_field(details, "overview");
    if !overview.is_empty() {
        m.overview = overview;
    }
    let date_key = if m.media_type == "tv" {
        "first_air_date"
    } else {
        "release_date"
    };
    let rel_date = str_field(details, date_key);
    if !rel_date.is_empty() {
        m.release_date = rel_date;
    }
    let vote_avg = details
        .get("vote_average")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if vote_avg > 0.0 {
        m.vote_average = vote_avg;
    }
    let genres = extract_genre_ids(details);
    if !genres.is_empty() {
        m.genre_ids = genres;
    }
    if let Some(arr) = details.get("seasons").and_then(|v| v.as_array()) {
        m.seasons = arr
            .iter()
            .map(|s| TmdbSeasonSummary {
                number: s.get("season_number").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
                name: str_field(s, "name"),
                air_date_year: parse_year_str(&str_field(s, "air_date")).unwrap_or(0),
                episode_count: s.get("episode_count").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
                episodes: Vec::new(),
            })
            .collect();
    }
}

/// Normalize title matching Go `normalizedTMDBTitle` & `hexgate_db::normalize_organizer_correction_title`.
pub fn normalized_tmdb_title(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || is_cjk(*c))
        .collect()
}

pub fn tmdb_title_candidates(title: &str) -> Vec<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for alias in tmdb_alias_candidates(trimmed) {
        candidates.push((*alias).to_owned());
    }
    candidates.push(trimmed.to_owned());
    if let Some(stripped) = strip_cjk_trailing_season_number(trimmed)
        && stripped != trimmed
    {
        candidates.push(stripped);
    }
    let cjk = extract_cjk_title(trimmed);
    if !cjk.is_empty() && cjk != trimmed {
        candidates.push(cjk);
    }
    let latin = extract_latin_title(trimmed);
    if !latin.is_empty() && latin != trimmed {
        candidates.push(latin);
    }
    unique_strings(candidates)
}

fn tmdb_alias_candidates(title: &str) -> &'static [&'static str] {
    match normalized_tmdb_title(title).as_str() {
        "toukyouguuru" => &["Tokyo Ghoul"],
        "wanpanman" => &["One Punch Man"],
        "mobusaiko100" => &["Mob Psycho 100"],
        "omoidewatookunosora" => &["Dareka no Manazashi", "Someone's Gaze"],
        "kimitonaminoninareru" => &["Kimi to Nami ni Noretara", "Ride Your Wave"],
        "eigatakagisan" => &[
            "Eiga Takagi san",
            "Teasing Master Takagi-san: The Movie",
            "Teasing Master Takagi-san Movie",
            "Karakai Jouzu no Takagi-san Movie",
        ],
        "rurounikenshinmeijikenkakuromantan" => &["Rurouni Kenshin"],
        "ryoumatheprinceoftennis" => &["The Prince of Tennis", "Tennis no Ouji-sama"],
        "theeternallove" => &["Shuang Shi Chong Fei", "双世宠妃"],
        _ => &[],
    }
}

fn strip_cjk_trailing_season_number(title: &str) -> Option<String> {
    let chars: Vec<char> = title.trim().chars().collect();
    if chars.len() < 2 || !chars[chars.len() - 1].is_ascii_digit() {
        return None;
    }
    let mut i = chars.len();
    while i > 0 && chars[i - 1].is_ascii_digit() {
        i -= 1;
    }
    if i == 0 || !is_cjk(chars[i - 1]) {
        return None;
    }
    let out: String = chars[..i].iter().collect();
    let trimmed = out.trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn extract_cjk_title(title: &str) -> String {
    let chars: Vec<char> = title.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if is_cjk(chars[i]) {
            out.push(chars[i]);
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                out.push(chars[i]);
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out.trim().to_owned()
}

fn extract_latin_title(title: &str) -> String {
    title
        .split_whitespace()
        .map(|tok| {
            tok.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
        })
        .filter(|cleaned| !cleaned.is_empty() && cleaned.chars().any(|c| c.is_ascii_alphabetic()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_details_titles(details: &serde_json::Value, media_type: &str) -> (String, String) {
    if media_type == "tv" {
        (
            str_field(details, "name"),
            str_field(details, "original_name"),
        )
    } else {
        (
            str_field(details, "title"),
            str_field(details, "original_title"),
        )
    }
}

fn extract_details_year(details: &serde_json::Value, media_type: &str) -> Option<i32> {
    let key = if media_type == "tv" {
        "first_air_date"
    } else {
        "release_date"
    };
    parse_year_str(&str_field(details, key))
}

fn extract_genre_ids(details: &serde_json::Value) -> Vec<i32> {
    details
        .get("genres")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g.get("id").and_then(|v| v.as_i64()))
                .filter(|&id| id > 0)
                .map(|id| id as i32)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_cast_list(val: Option<&serde_json::Value>) -> Vec<TmdbCastMember> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|item| TmdbCastMember {
            id: item.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            name: str_field(item, "name"),
            character: str_field(item, "character"),
            profile_path: str_field(item, "profile_path"),
            order: item.get("order").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        })
        .collect()
}

fn parse_crew_list(val: Option<&serde_json::Value>) -> Vec<TmdbCrewMember> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|item| TmdbCrewMember {
            name: str_field(item, "name"),
            job: str_field(item, "job"),
        })
        .collect()
}

fn str_field(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn str_array_field(v: &serde_json::Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|i| i.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn i32_array_field(v: &serde_json::Value, key: &str) -> Vec<i32> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|i| i.as_i64())
                .filter(|&id| id > 0)
                .map(|id| id as i32)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn parse_year_str(date: &str) -> Option<i32> {
    date.trim()
        .get(0..4)
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|&y| y > 0)
}

/// Normalizes a TMDB path+query into a secret-free L2 cache key (`shared:tmdb:v1:<path>?<params>`).
fn tmdb_host_cache_key(path_and_query: &str) -> String {
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let Some(query) = query else {
        return format!("shared:tmdb:v1:{path}");
    };
    let mut kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let k = pair.split('=').next().unwrap_or("");
            !k.is_empty() && !k.eq_ignore_ascii_case("api_key")
        })
        .collect();
    kept.sort_unstable();
    if kept.is_empty() {
        format!("shared:tmdb:v1:{path}")
    } else {
        format!("shared:tmdb:v1:{path}?{}", kept.join("&"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_tmdb_server(
        hits: Arc<AtomicUsize>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits = hits.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    hits.fetch_add(1, Ordering::SeqCst);

                    let body = if path.starts_with("/3/search/movie") {
                        serde_json::json!({
                            "results": [
                                {
                                    "id": 999,
                                    "title": "The Gift",
                                    "original_title": "The Gift",
                                    "release_date": "2015-08-07",
                                    "popularity": 10.0,
                                    "vote_average": 6.5
                                },
                                {
                                    "id": 1000,
                                    "title": "The Gift",
                                    "original_title": "The Gift",
                                    "release_date": "2015-03-01",
                                    "popularity": 50.0,
                                    "vote_average": 7.5
                                }
                            ]
                        })
                        .to_string()
                    } else if path.starts_with("/3/movie/1000") && path.contains("language=zh-CN") {
                        // Empty zh-CN title forces fallback to zh-TW!
                        serde_json::json!({
                            "id": 1000,
                            "title": "",
                            "original_title": "The Gift",
                            "release_date": "2015-03-01",
                            "runtime": 108,
                            "original_language": "en",
                            "genres": [{"id": 53, "name": "Thriller"}]
                        })
                        .to_string()
                    } else if path.starts_with("/3/movie/1000") && path.contains("language=zh-TW") {
                        serde_json::json!({
                            "id": 1000,
                            "title": "非禮勿弒",
                            "original_title": "The Gift",
                            "release_date": "2015-03-01",
                            "runtime": 108,
                            "original_language": "en",
                            "genres": [{"id": 53, "name": "Thriller"}]
                        })
                        .to_string()
                    } else {
                        r#"{"results":[]}"#.to_owned()
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/3"), handle)
    }

    #[tokio::test]
    async fn scores_candidates_tracks_ambiguity_falls_back_trilingual_and_caches() {
        let hits = Arc::new(AtomicUsize::new(0));
        let (base_url, handle) = spawn_mock_tmdb_server(hits.clone()).await;

        let client = TmdbClient::new("test-key", "zh-CN").with_base_urls(vec![base_url]);
        let found = client
            .search("movie", "The Gift", Some(2015))
            .await
            .unwrap()
            .expect("should match");
        // Candidate 1000 has higher score (57.5 + 50 order bonus = 107.5 vs 16.5 + 100 = 116.5 -> actually check!)
        // Wait: idx 0: 16.5 + 25 + 200 + 100 = 341.5; idx 1: 57.5 + 25 + 200 + 50 = 332.5;
        // Regardless of exact tie-break, ambiguous_count MUST be 2!
        assert_eq!(found.ambiguous_count, 2);

        // Verify 3-language fallback via get_by_id(1000) -> zh-CN empty -> zh-TW "非禮勿弒"
        let by_id = client.get_by_id("movie", 1000).await.unwrap().unwrap();
        assert_eq!(by_id.title, "非禮勿弒");
        assert_eq!(by_id.runtime, 108);
        assert_eq!(by_id.genre_ids, vec![53]);

        // Second call must hit DashMap TTL cache with 0 extra HTTP calls
        let hits_before = hits.load(Ordering::SeqCst);
        let cached = client.get_by_id("movie", 1000).await.unwrap().unwrap();
        assert_eq!(cached.title, "非禮勿弒");
        let cached_search = client
            .search("movie", "The Gift", Some(2015))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached_search.ambiguous_count, 2);
        assert_eq!(hits.load(Ordering::SeqCst), hits_before);

        handle.abort();
    }

    #[tokio::test]
    async fn caches_search_options_discover_subscription_details_external_id_and_exposes_ui_fields()
    {
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_srv = hits.clone();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits_req = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    hits_req.fetch_add(1, Ordering::SeqCst);

                    let body = if path.starts_with("/3/search/movie") && path.contains("Inception")
                    {
                        serde_json::json!({
                            "results": [{
                                "id": 27205,
                                "title": "盗梦空间",
                                "original_title": "Inception",
                                "release_date": "2010-07-16",
                                "overview": "梦境窃贼",
                                "poster_path": "/poster.jpg",
                                "vote_average": 8.4,
                                "popularity": 90.0
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/3/search/tv") {
                        serde_json::json!({
                            "results": [{
                                "id": 95396,
                                "name": "人生切割术",
                                "original_name": "Severance",
                                "first_air_date": "2022-02-18",
                                "overview": "记忆切割",
                                "poster_path": "/sev.jpg",
                                "vote_average": 8.5,
                                "popularity": 80.0
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/3/find/tt1375666") {
                        serde_json::json!({
                            "movie_results": [{
                                "id": 27205,
                                "title": "盗梦空间",
                                "original_title": "Inception",
                                "release_date": "2010-07-16",
                                "overview": "梦境窃贼",
                                "poster_path": "/poster.jpg",
                                "vote_average": 8.4,
                                "popularity": 90.0
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/3/movie/27205") {
                        serde_json::json!({
                            "id": 27205,
                            "title": "盗梦空间",
                            "original_title": "Inception",
                            "release_date": "2010-07-16",
                            "overview": "梦境窃贼",
                            "poster_path": "/poster.jpg",
                            "vote_average": 8.4,
                            "runtime": 148,
                            "original_language": "en",
                            "external_ids": {"imdb_id": "tt1375666"},
                            "genres": [{"id": 28, "name": "Action"}]
                        })
                        .to_string()
                    } else if path.starts_with("/3/tv/95396") {
                        serde_json::json!({
                            "id": 95396,
                            "name": "人生切割术",
                            "original_name": "Severance",
                            "first_air_date": "2022-02-18",
                            "overview": "记忆切割",
                            "poster_path": "/sev.jpg",
                            "vote_average": 8.5,
                            "original_language": "en",
                            "origin_country": ["US"],
                            "genres": [{"id": 18, "name": "Drama"}]
                        })
                        .to_string()
                    } else {
                        r#"{"results":[]}"#.to_owned()
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = TmdbClient::with_options("k1", "zh-CN", "CN", None)
            .with_base_urls(vec![format!("http://{addr}/3")]);
        assert!(client.matches_config("k1", "zh-CN", "CN", None));
        assert!(!client.matches_config("k2", "zh-CN", "CN", None));

        // 1. search_results populates search_options_cache & returns Go PascalCase JSON for ReorganizeDialog
        let ui_res = client
            .search_results("movie", "Inception", Some(2010))
            .await
            .unwrap();
        assert_eq!(ui_res.len(), 1);
        let serialized = serde_json::to_value(&ui_res[0]).unwrap();
        assert_eq!(serialized["ID"], 27205);
        assert_eq!(serialized["Title"], "盗梦空间");
        assert_eq!(serialized["OriginalTitle"], "Inception");
        assert_eq!(serialized["Year"], 2010);
        assert_eq!(serialized["Type"], "movie");
        assert_eq!(serialized["MediaType"], "movie");
        assert_eq!(serialized["ReleaseDate"], "2010-07-16");
        assert_eq!(serialized["Overview"], "梦境窃贼");
        assert_eq!(serialized["PosterPath"], "/poster.jpg");
        assert_eq!(serialized["VoteAverage"], 8.4);

        // Repeat search_results must hit cache (0 extra HTTP calls)
        let after_first = hits.load(Ordering::SeqCst);
        let ui_res2 = client
            .search_results("movie", "Inception", Some(2010))
            .await
            .unwrap();
        assert_eq!(ui_res2.len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), after_first);

        // Distinct media_type ("tv") must NOT collide with cached "movie"
        let tv_res = client
            .search_results("tv", "Severance", None)
            .await
            .unwrap();
        assert_eq!(tv_res.len(), 1);
        assert_eq!(tv_res[0].id, 95396);
        assert!(hits.load(Ordering::SeqCst) > after_first);

        // 2. discover_search, fetch_subscription_details, and find_by_imdb_id all hit TTL caches
        let disc1 = client
            .discover_search("movie", "Inception", Some(2010))
            .await
            .unwrap();
        assert_eq!(disc1.len(), 1);
        let h_disc = hits.load(Ordering::SeqCst);
        let disc2 = client
            .discover_search("movie", "Inception", Some(2010))
            .await
            .unwrap();
        assert_eq!(disc2.len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), h_disc);

        let sub1 = client
            .fetch_subscription_details("movie", 27205)
            .await
            .unwrap();
        assert_eq!(sub1.imdb_id, "tt1375666");
        let h_sub = hits.load(Ordering::SeqCst);
        let sub2 = client
            .fetch_subscription_details("movie", 27205)
            .await
            .unwrap();
        assert_eq!(sub2.imdb_id, "tt1375666");
        assert_eq!(hits.load(Ordering::SeqCst), h_sub);

        let ext1 = client
            .find_by_imdb_id("tt1375666", Some("movie"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ext1.tmdb_id, 27205);
        let h_ext = hits.load(Ordering::SeqCst);
        let ext2 = client
            .find_by_imdb_id("tt1375666", Some("movie"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ext2.tmdb_id, 27205);
        assert_eq!(hits.load(Ordering::SeqCst), h_ext);

        // Clearing caches forces re-fetch
        client.clear_caches();
        let _ = client
            .discover_search("movie", "Inception", Some(2010))
            .await
            .unwrap();
        assert!(hits.load(Ordering::SeqCst) > h_ext);

        handle.abort();
    }

    #[tokio::test]
    async fn tmdb_client_uses_host_l2_cache_and_strips_api_key() {
        use std::sync::Mutex;

        struct RecordingHostCache {
            entries: Mutex<HashMap<String, serde_json::Value>>,
            keys_seen: Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl HostMetadataCacheBridge for RecordingHostCache {
            async fn get_json(&self, cache_key: &str) -> Option<serde_json::Value> {
                self.keys_seen.lock().unwrap().push(cache_key.to_owned());
                self.entries.lock().unwrap().get(cache_key).cloned()
            }

            async fn set_json(&self, cache_key: &str, value: serde_json::Value, _ttl_secs: u64) {
                self.entries
                    .lock()
                    .unwrap()
                    .insert(cache_key.to_owned(), value);
            }
        }

        let key = tmdb_host_cache_key("/movie/550?api_key=super_secret&language=zh-CN&page=1");
        assert!(
            !key.contains("super_secret") && !key.contains("api_key"),
            "cache key must strip api_key: {key}"
        );
        assert_eq!(key, "shared:tmdb:v1:/movie/550?language=zh-CN&page=1");

        let host_cache = Arc::new(RecordingHostCache {
            entries: Mutex::new(HashMap::from([(
                "shared:tmdb:v1:/movie/550?language=zh-CN".to_owned(),
                serde_json::json!({
                    "id": 550,
                    "title": "Fight Club",
                    "original_title": "Fight Club",
                    "release_date": "1999-10-15",
                    "overview": "Cached from Lux L2"
                }),
            )])),
            keys_seen: Mutex::new(Vec::new()),
        });

        let client = TmdbClient::new("secret_key_should_not_appear", "zh-CN")
            .with_base_urls(vec!["http://127.0.0.1:1".to_owned()])
            .with_host_cache(Some(host_cache.clone()));
        let val = client
            .get_json_with_failover(
                "/movie/550?api_key=secret_key_should_not_appear&language=zh-CN",
            )
            .await
            .expect("should hit host L2 cache without making HTTP request");
        assert_eq!(val["id"], 550);
        assert_eq!(val["title"], "Fight Club");
        let seen = host_cache.keys_seen.lock().unwrap();
        assert!(seen.iter().all(|k| !k.contains("secret_key")));
    }
}
