//! Douban mobile API scraper & TMDB fallback client (aligned with Go `douban.go`).

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use hexgate_core::{HexError, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::parser::contains_cjk;

const DEFAULT_DOUBAN_BASE_URL: &str = "https://m.douban.com/rexxar/api/v2";
const DOUBAN_FRESH_TTL: Duration = Duration::from_secs(6 * 3600);
const DOUBAN_NEGATIVE_TTL: Duration = Duration::from_secs(3600);
const MAX_DOUBAN_CACHE_ENTRIES: usize = 1024;
const DOUBAN_MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DoubanSubject {
    pub id: String,
    pub title: String,
    pub original_title: String,
    pub year: Option<i32>,
    pub media_type: String,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub rating: f64,
    #[serde(default)]
    pub poster_url: String,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub cast_cn: Vec<String>,
}

#[derive(Clone)]
struct DoubanCacheEntry<T> {
    value: T,
    expires_at: Instant,
}

impl<T> DoubanCacheEntry<T> {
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

fn re_latin_tail() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s+[A-Za-z][A-Za-z0-9 .'’\-]*$").unwrap())
}

fn re_imdb_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\b(tt\d{6,9})\b").unwrap())
}

/// Clean Douban character role names (Go `CleanDoubanCharacterRole`):
/// keeps Chinese character name while stripping trailing Latin noise and generic job placeholders.
pub fn clean_douban_character_role(role: &str) -> String {
    let mut s = role.trim().to_owned();
    if s.is_empty() {
        return String::new();
    }
    if contains_cjk(&s) {
        s = re_latin_tail().replace(&s, "").trim().to_owned();
    }
    match s.to_lowercase().as_str() {
        "演员" | "配音" | "配音演员" | "导演" | "编剧" | "制片人" | "主演" | "actor"
        | "actress" | "voice" | "director" | "writer" | "producer" => String::new(),
        _ => s,
    }
}

/// Extract an IMDb ID (`tt1234567`) from text or metadata payload.
pub fn extract_imdb_id(text: &str) -> Option<String> {
    re_imdb_id()
        .captures(text)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_owned())
}

fn douban_cache_put<T>(
    map: &DashMap<String, DoubanCacheEntry<T>>,
    key: String,
    value: T,
    ttl: Duration,
) {
    if map.len() >= MAX_DOUBAN_CACHE_ENTRIES {
        let now = Instant::now();
        map.retain(|_, v| now < v.expires_at);
        if map.len() >= MAX_DOUBAN_CACHE_ENTRIES {
            map.clear();
        }
    }
    map.insert(key, DoubanCacheEntry::new(value, ttl));
}

pub struct DoubanClient {
    base_url: String,
    proxy_url: String,
    http: reqwest::Client,
    search_cache: DashMap<String, DoubanCacheEntry<Vec<DoubanSubject>>>,
    detail_cache: DashMap<String, DoubanCacheEntry<Option<DoubanSubject>>>,
    imdb_cache: DashMap<String, DoubanCacheEntry<Option<String>>>,
    imdb_subject_cache: DashMap<String, DoubanCacheEntry<Option<DoubanSubject>>>,
}

impl Default for DoubanClient {
    fn default() -> Self {
        Self::new()
    }
}

impl DoubanClient {
    pub fn new() -> Self {
        Self::with_proxy(None)
    }

    pub fn with_proxy(proxy_url: Option<&str>) -> Self {
        let proxy_norm = proxy_url.map(str::trim).unwrap_or("").to_owned();
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .pool_max_idle_per_host(6);
        if !proxy_norm.is_empty()
            && let Ok(p) = reqwest::Proxy::all(&proxy_norm)
        {
            builder = builder.proxy(p);
        }
        let http = builder.build().unwrap_or_default();
        Self {
            base_url: DEFAULT_DOUBAN_BASE_URL.to_owned(),
            proxy_url: proxy_norm,
            http,
            search_cache: DashMap::new(),
            detail_cache: DashMap::new(),
            imdb_cache: DashMap::new(),
            imdb_subject_cache: DashMap::new(),
        }
    }

    pub fn matches_config(&self, proxy_url: Option<&str>) -> bool {
        self.proxy_url == proxy_url.map(str::trim).unwrap_or("")
    }

    pub fn clear_caches(&self) {
        self.search_cache.clear();
        self.detail_cache.clear();
        self.imdb_cache.clear();
        self.imdb_subject_cache.clear();
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Search Douban subjects (returns all filtered matches; useful for Stage 3 `/api/discover/search`).
    pub async fn search_subjects(
        &self,
        query: &str,
        media_type: &str,
    ) -> Result<Vec<DoubanSubject>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mt = media_type.trim().to_ascii_lowercase();
        let cache_key = format!("{mt}|{}", q.to_lowercase());
        if let Some(hit) = self
            .search_cache
            .get(&cache_key)
            .filter(|e| e.is_fresh())
            .map(|e| e.value.clone())
        {
            return Ok(hit);
        }

        let search_type = if mt == "tv" { "tv" } else { "movie" };
        let endpoint = format!(
            "{}/search?q={}&type={}",
            self.base_url,
            urlencoding::encode(q),
            search_type
        );
        let resp = self
            .http
            .get(&endpoint)
            .header("User-Agent", DOUBAN_MOBILE_UA)
            .header("Referer", "https://m.douban.com/")
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(HexError::upstream(format!(
                "douban HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;

        let mut results = Vec::new();
        if let Some(items) = val
            .get("subjects")
            .and_then(|s| s.get("items"))
            .and_then(|i| i.as_array())
        {
            for item in items {
                let target_type = item
                    .get("target_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if mt == "tv" && !target_type.is_empty() && target_type != "tv" {
                    continue;
                }
                if mt == "movie" && !target_type.is_empty() && target_type != "movie" {
                    continue;
                }
                let Some(target) = item.get("target") else {
                    continue;
                };
                let title = target
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if title.is_empty() {
                    continue;
                }
                let orig = target
                    .get("original_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let year = target
                    .get("year")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .filter(|&y| y > 0);
                let resolved_type = if !mt.is_empty() && (mt == "movie" || mt == "tv") {
                    mt.clone()
                } else if target_type == "tv" || target_type == "movie" {
                    target_type
                } else {
                    "movie".to_owned()
                };
                let rating = target
                    .get("rating")
                    .and_then(|r| r.get("value"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let poster_url = target
                    .get("cover_url")
                    .or_else(|| target.get("pic").and_then(|p| p.get("normal")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let card_subtitle = target
                    .get("card_subtitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let imdb_id = target
                    .get("imdb_id")
                    .and_then(|v| v.as_str())
                    .and_then(extract_imdb_id)
                    .or_else(|| extract_imdb_id(&card_subtitle))
                    .unwrap_or_default();

                results.push(DoubanSubject {
                    id: target
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    title,
                    original_title: orig,
                    year,
                    media_type: resolved_type,
                    imdb_id,
                    rating,
                    poster_url,
                    overview: card_subtitle,
                    cast_cn: Vec::new(),
                });
            }
        }

        let ttl = if results.is_empty() {
            DOUBAN_NEGATIVE_TTL
        } else {
            DOUBAN_FRESH_TTL
        };
        douban_cache_put(&self.search_cache, cache_key, results.clone(), ttl);
        Ok(results)
    }

    /// Return the best matching Douban subject (Go `SearchSubject`).
    pub async fn search_subject(
        &self,
        query: &str,
        media_type: &str,
    ) -> Result<Option<DoubanSubject>> {
        let subjects = self.search_subjects(query, media_type).await?;
        Ok(subjects.into_iter().next())
    }

    /// Fetch Douban subject detail (including IMDb ID, original title, overview, and Chinese cast).
    pub async fn get_subject_detail(
        &self,
        subject_id: &str,
        media_type: &str,
    ) -> Result<Option<DoubanSubject>> {
        let sid = subject_id.trim();
        if sid.is_empty() {
            return Ok(None);
        }
        let kind = if media_type.eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let cache_key = format!("{kind}:{sid}");
        if let Some(hit) = self
            .detail_cache
            .get(&cache_key)
            .filter(|e| e.is_fresh())
            .map(|e| e.value.clone())
        {
            return Ok(hit);
        }

        let endpoint = format!("{}/{kind}/{sid}", self.base_url);
        let resp = self
            .http
            .get(&endpoint)
            .header("User-Agent", DOUBAN_MOBILE_UA)
            .header(
                "Referer",
                format!("https://m.douban.com/movie/subject/{sid}/"),
            )
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            self.detail_cache
                .insert(cache_key, DoubanCacheEntry::new(None, DOUBAN_NEGATIVE_TTL));
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(HexError::upstream(format!(
                "douban detail HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body_text = resp
            .text()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        let val: serde_json::Value =
            serde_json::from_str(&body_text).map_err(|e| HexError::Parse(e.to_string()))?;

        let title = val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if title.is_empty() {
            self.detail_cache
                .insert(cache_key, DoubanCacheEntry::new(None, DOUBAN_NEGATIVE_TTL));
            return Ok(None);
        }
        let original_title = val
            .get("original_title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        let year = val
            .get("year")
            .and_then(|v| v.as_str())
            .and_then(|s| s.trim().parse::<i32>().ok())
            .filter(|&y| y > 0);
        let imdb_id = val
            .get("imdb_id")
            .and_then(|v| v.as_str())
            .and_then(extract_imdb_id)
            .or_else(|| extract_imdb_id(&body_text))
            .unwrap_or_default();
        let rating = val
            .get("rating")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let poster_url = val
            .get("pic")
            .and_then(|p| p.get("large").or_else(|| p.get("normal")))
            .or_else(|| val.get("cover_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        let overview = val
            .get("intro")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        let cast_cn = val
            .get("actors")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let subj = Some(DoubanSubject {
            id: sid.to_owned(),
            title,
            original_title,
            year,
            media_type: kind.to_owned(),
            imdb_id,
            rating,
            poster_url,
            overview,
            cast_cn,
        });
        douban_cache_put(
            &self.detail_cache,
            cache_key,
            subj.clone(),
            DOUBAN_FRESH_TTL,
        );
        Ok(subj)
    }

    /// Resolve an IMDb ID (`tt...`) for a title via Douban search + detail with cross-request TTL caching.
    pub async fn lookup_imdb_id(&self, query: &str, media_type: &str) -> Result<Option<String>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(None);
        }
        let mt = media_type.trim().to_ascii_lowercase();
        let cache_key = format!("{mt}|{}", q.to_lowercase());
        if let Some(hit) = self
            .imdb_cache
            .get(&cache_key)
            .filter(|e| e.is_fresh())
            .map(|e| e.value.clone())
        {
            return Ok(hit);
        }

        let mut imdb: Option<String> = None;
        if let Some(subj) = self.search_subject(q, &mt).await? {
            if !subj.imdb_id.trim().is_empty() {
                imdb = Some(subj.imdb_id);
            } else if !subj.id.trim().is_empty()
                && let Some(detail) = self.get_subject_detail(&subj.id, &subj.media_type).await?
                && !detail.imdb_id.trim().is_empty()
            {
                imdb = Some(detail.imdb_id);
            }
        }

        let ttl = if imdb.is_some() {
            DOUBAN_FRESH_TTL
        } else {
            DOUBAN_NEGATIVE_TTL
        };
        douban_cache_put(&self.imdb_cache, cache_key, imdb.clone(), ttl);
        Ok(imdb)
    }

    /// Lookup a Douban subject by IMDb ID (`tt...`) with cross-request TTL caching.
    pub async fn find_by_imdb_id(&self, imdb_id: &str) -> Result<Option<DoubanSubject>> {
        let Some(clean_imdb) = extract_imdb_id(imdb_id) else {
            return Ok(None);
        };
        let cache_key = clean_imdb.to_ascii_lowercase();
        if let Some(hit) = self
            .imdb_subject_cache
            .get(&cache_key)
            .filter(|e| e.is_fresh())
            .map(|e| e.value.clone())
        {
            return Ok(hit);
        }

        let mut found = self.search_subject(&clean_imdb, "").await?;
        if let Some(ref mut subj) = found {
            if subj.imdb_id.is_empty() {
                subj.imdb_id = clean_imdb.clone();
            }
            if !subj.id.is_empty()
                && let Ok(Some(detail)) = self.get_subject_detail(&subj.id, &subj.media_type).await
            {
                *subj = detail;
            }
        }
        let ttl = if found.is_some() {
            DOUBAN_FRESH_TTL
        } else {
            DOUBAN_NEGATIVE_TTL
        };
        douban_cache_put(&self.imdb_subject_cache, cache_key, found.clone(), ttl);
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn cleans_roles_and_extracts_imdb_id() {
        assert_eq!(clean_douban_character_role("罗辑 Luo Ji"), "罗辑");
        assert_eq!(clean_douban_character_role("演员"), "");
        assert_eq!(clean_douban_character_role("Actor"), "");
        assert_eq!(
            extract_imdb_id("IMDb: tt1375666 / Inception").as_deref(),
            Some("tt1375666")
        );
    }

    #[tokio::test]
    async fn searches_and_fetches_detail_from_mock_douban() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = if path.starts_with("/search") {
                        serde_json::json!({
                            "subjects": {
                                "items": [
                                    {
                                        "target_type": "movie",
                                        "target": {
                                            "id": "3541415",
                                            "title": "盗梦空间",
                                            "original_title": "Inception",
                                            "year": "2010",
                                            "rating": {"value": 9.4}
                                        }
                                    }
                                ]
                            }
                        })
                        .to_string()
                    } else {
                        serde_json::json!({
                            "id": "3541415",
                            "title": "盗梦空间",
                            "original_title": "Inception",
                            "year": "2010",
                            "imdb_id": "tt1375666",
                            "intro": "梦境窃贼",
                            "actors": [{"name": "莱昂纳多·迪卡普里奥"}]
                        })
                        .to_string()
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

        let client = DoubanClient::new().with_base_url(format!("http://{addr}"));
        let subj = client
            .search_subject("盗梦空间", "movie")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(subj.id, "3541415");
        assert_eq!(subj.original_title, "Inception");
        assert_eq!(subj.year, Some(2010));

        let detail = client
            .get_subject_detail("3541415", "movie")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail.imdb_id, "tt1375666");
        assert_eq!(detail.cast_cn, vec!["莱昂纳多·迪卡普里奥"]);

        handle.abort();
    }

    #[tokio::test]
    async fn caches_douban_search_detail_and_imdb_lookups_with_type_isolation() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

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

                    let body = if path.starts_with("/search") && path.contains("type=tv") {
                        serde_json::json!({
                            "subjects": {
                                "items": [{
                                    "target_type": "tv",
                                    "target": {
                                        "id": "99001",
                                        "title": "人生切割术",
                                        "original_title": "Severance",
                                        "year": "2022"
                                    }
                                }]
                            }
                        })
                        .to_string()
                    } else if path.starts_with("/search") {
                        serde_json::json!({
                            "subjects": {
                                "items": [{
                                    "target_type": "movie",
                                    "target": {
                                        "id": "3541415",
                                        "title": "盗梦空间",
                                        "original_title": "Inception",
                                        "year": "2010"
                                    }
                                }]
                            }
                        })
                        .to_string()
                    } else if path.starts_with("/movie/3541415") {
                        serde_json::json!({
                            "id": "3541415",
                            "title": "盗梦空间",
                            "original_title": "Inception",
                            "year": "2010",
                            "imdb_id": "tt1375666"
                        })
                        .to_string()
                    } else {
                        serde_json::json!({
                            "id": "99001",
                            "title": "人生切割术",
                            "original_title": "Severance",
                            "year": "2022",
                            "imdb_id": "tt11280740"
                        })
                        .to_string()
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

        let client = DoubanClient::with_proxy(None).with_base_url(format!("http://{addr}"));
        assert!(client.matches_config(None));
        assert!(!client.matches_config(Some("http://127.0.0.1:7890")));

        // 1. lookup_imdb_id caches search + detail + imdb result
        let imdb1 = client.lookup_imdb_id("盗梦空间", "movie").await.unwrap();
        assert_eq!(imdb1.as_deref(), Some("tt1375666"));
        let hits_after_movie = hits.load(Ordering::SeqCst);
        let imdb2 = client.lookup_imdb_id("盗梦空间", "movie").await.unwrap();
        assert_eq!(imdb2.as_deref(), Some("tt1375666"));
        assert_eq!(hits.load(Ordering::SeqCst), hits_after_movie);

        // 2. Different media_type ("tv") is isolated in cache
        let tv_imdb = client.lookup_imdb_id("人生切割术", "tv").await.unwrap();
        assert_eq!(tv_imdb.as_deref(), Some("tt11280740"));
        assert!(hits.load(Ordering::SeqCst) > hits_after_movie);

        // 3. find_by_imdb_id hits TTL cache on second call
        let by_imdb1 = client.find_by_imdb_id("tt1375666").await.unwrap().unwrap();
        assert_eq!(by_imdb1.id, "3541415");
        let hits_after_imdb = hits.load(Ordering::SeqCst);
        let by_imdb2 = client.find_by_imdb_id("tt1375666").await.unwrap().unwrap();
        assert_eq!(by_imdb2.id, "3541415");
        assert_eq!(hits.load(Ordering::SeqCst), hits_after_imdb);

        client.clear_caches();
        let _ = client.lookup_imdb_id("盗梦空间", "movie").await.unwrap();
        assert!(hits.load(Ordering::SeqCst) > hits_after_imdb);

        handle.abort();
    }
}
