//! IP geolocation lookup with `IpLocationConfig`, Go-compatible `iphiofd` MD5 API,
//! `ip138` (`ipshudi.com`) HTML fallback, bounded in-memory `DashMap`, and SQLite `ip_location_cache`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use hexgate_core::config::IpLocationConfig;
use hexgate_core::{HexError, Result};
use hexgate_db::{parse_compat_timestamp, Store};
use md5::{Digest as _, Md5};
use rand::Rng as _;
use serde::{Deserialize, Serialize};

const MAX_MEM_CACHE_ENTRIES: usize = 4096;
const DEFAULT_MEM_CACHE_TTL: Duration = Duration::from_secs(3600);
const DEFAULT_DB_CACHE_TTL_DAYS: i64 = 7;
const MAX_IP138_BODY_BYTES: usize = 512 * 1024;
const DEFAULT_TRANSIENT_RETRIES: usize = 2;
const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(150);
const REPORT_COOLDOWN: Duration = Duration::from_secs(15 * 60);
const DEFAULT_HIOFD_API_URL: &str = "https://toola.hiofd.com/router/rest";
const DEFAULT_IP138_URL_TEMPLATE: &str = "https://www.ipshudi.com/{ip}.htm";
const HIOFD_SERVICE_ID: &str = "IpQuery";
const HIOFD_KEY: &str = "key11";
const HIOFD_PWD: &str = "pwd11";
const HIOFD_P_STR: &str = "3kp";
const HIOFD_TAIL: &str = "135";
const HIOFD_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpLocation {
    pub ip: String,
    pub country: String,
    pub region: String,
    pub city: String,
    pub isp: String,
    pub label: String,
}

/// Rich Go-parity geolocation info (`internal/iplocation/service.go` `Info`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IpLocationInfo {
    pub provider: String,
    pub ip: String,
    pub location: String,
    pub district: String,
    pub street: String,
    pub isp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    pub formatted: String,
    pub queried_at: String,
}

impl IpLocationInfo {
    pub fn to_ip_location(&self) -> IpLocation {
        let parts: Vec<&str> = self
            .location
            .split(" · ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let country = parts.first().copied().unwrap_or("").to_owned();
        let region = parts.get(1).copied().unwrap_or("").to_owned();
        let city = if !self.district.trim().is_empty() {
            self.district.trim().to_owned()
        } else {
            parts.get(2).copied().unwrap_or("").to_owned()
        };
        let label = if !self.formatted.trim().is_empty() {
            self.formatted.trim().to_owned()
        } else {
            format_location_label(&country, &region, &city, &self.isp)
        };
        IpLocation {
            ip: self.ip.clone(),
            country,
            region,
            city,
            isp: self.isp.clone(),
            label,
        }
    }
}

#[derive(Clone)]
struct CachedIpLocation {
    info: IpLocationInfo,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct IpLocationService {
    store: Store,
    config: Arc<RwLock<IpLocationConfig>>,
    cache: Arc<DashMap<String, CachedIpLocation>>,
    http: Arc<RwLock<reqwest::Client>>,
    proxy_url: Arc<RwLock<Option<String>>>,
    cloud_url_override: Arc<RwLock<Option<String>>>,
    cloud_api_key_override: Arc<RwLock<Option<String>>>,
    report_cooldown: Arc<DashMap<String, Instant>>,
    retry_delay: Duration,
    ip138_url_template: Arc<RwLock<String>>,
}

impl IpLocationService {
    pub fn new(store: Store) -> Self {
        Self::new_with_config(store, IpLocationConfig::default())
    }

    pub fn new_with_config(store: Store, config: IpLocationConfig) -> Self {
        let proxy = extract_config_str(&config, &["proxy_url", "proxy"]);
        let http = build_ip_http_client(config.timeout_seconds, proxy.as_deref());
        Self {
            store,
            config: Arc::new(RwLock::new(config)),
            cache: Arc::new(DashMap::new()),
            http: Arc::new(RwLock::new(http)),
            proxy_url: Arc::new(RwLock::new(proxy)),
            cloud_url_override: Arc::new(RwLock::new(None)),
            cloud_api_key_override: Arc::new(RwLock::new(None)),
            report_cooldown: Arc::new(DashMap::new()),
            retry_delay: DEFAULT_RETRY_BACKOFF,
            ip138_url_template: Arc::new(RwLock::new(DEFAULT_IP138_URL_TEMPLATE.to_owned())),
        }
    }

    /// Update runtime `IpLocationConfig`, rebuild the underlying HTTP client when timeout/proxy
    /// changes (clearing any stale proxy when removed from config), and clear in-memory caches so
    /// changes take effect immediately.
    pub fn update_config(&self, config: IpLocationConfig) {
        let proxy_from_cfg = extract_config_str(&config, &["proxy_url", "proxy"]);
        self.update_config_with_proxy(config, proxy_from_cfg.as_deref());
    }

    /// Update runtime `IpLocationConfig` together with an explicit proxy override, rebuilding
    /// the HTTP client cleanly.
    pub fn update_config_with_proxy(&self, config: IpLocationConfig, proxy_url: Option<&str>) {
        let clean_proxy = proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Ok(mut pg) = self.proxy_url.write() {
            *pg = clean_proxy.clone();
        }
        let rebuilt = build_ip_http_client(config.timeout_seconds, clean_proxy.as_deref());
        if let Ok(mut hg) = self.http.write() {
            *hg = rebuilt;
        }
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
        self.cache.clear();
        self.report_cooldown.clear();
    }

    pub fn config(&self) -> IpLocationConfig {
        self.config
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Configure an explicit shared cloud IP cache URL (`HEXGATE_CLOUD_URL` override).
    pub fn with_cloud_url(
        self,
        cloud_url: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        let url = cloud_url.into().trim().trim_end_matches('/').to_owned();
        if let Ok(mut g) = self.cloud_url_override.write() {
            *g = (!url.is_empty()).then_some(url);
        }
        if let Ok(mut g) = self.cloud_api_key_override.write() {
            *g = api_key
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        }
        self
    }

    /// Configure transient retry backoff delay (useful for fast deterministic unit tests).
    pub fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    fn http_client(&self) -> reqwest::Client {
        self.http
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| build_ip_http_client(10, None))
    }

    fn resolve_cloud_config(&self, cfg: &IpLocationConfig) -> Option<(String, Option<String>)> {
        let url = self
            .cloud_url_override
            .read()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| {
                extract_config_str(
                    cfg,
                    &["cloud_url", "hexgate_cloud_url", "shared_library_url"],
                )
            })
            .or_else(|| {
                std::env::var("HEXGATE_CLOUD_URL")
                    .ok()
                    .map(|s| s.trim().trim_end_matches('/').to_owned())
                    .filter(|s| !s.is_empty())
            })?;
        let clean_url = url.trim().trim_end_matches('/').to_owned();
        if clean_url.is_empty() {
            return None;
        }
        let api_key = self
            .cloud_api_key_override
            .read()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| {
                extract_config_str(cfg, &["cloud_api_key", "hexgate_cloud_api_key"])
            })
            .or_else(|| {
                std::env::var("HEXGATE_CLOUD_API_KEY")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
        Some((clean_url, api_key))
    }

    /// Override upstream endpoints (primarily for deterministic integration tests or self-hosted mirrors).
    pub fn with_custom_endpoints(
        self,
        iphiofd_url: Option<String>,
        ip138_url_template: Option<String>,
    ) -> Self {
        if let Some(url) = iphiofd_url
            && let Ok(mut guard) = self.config.write()
        {
            guard.iphiofd_url = url;
        }
        if let Some(tpl) = ip138_url_template
            && let Ok(mut guard) = self.ip138_url_template.write()
        {
            *guard = tpl;
        }
        self
    }

    fn mem_cache_ttl(&self, cfg: &IpLocationConfig) -> Duration {
        if cfg.cache_ttl_seconds > 0 {
            Duration::from_secs(cfg.cache_ttl_seconds.clamp(60, 7 * 86_400))
        } else {
            DEFAULT_MEM_CACHE_TTL
        }
    }

    fn db_cache_ttl_days(&self, cfg: &IpLocationConfig) -> i64 {
        if cfg.cache_ttl_days > 0 {
            (cfg.cache_ttl_days as i64).clamp(1, 90)
        } else {
            DEFAULT_DB_CACHE_TTL_DAYS
        }
    }

    fn insert_mem_cache(&self, ip: String, info: IpLocationInfo, ttl: Duration) {
        let now = Instant::now();
        if self.cache.len() >= MAX_MEM_CACHE_ENTRIES {
            self.cache.retain(|_, v| v.expires_at > now);
            if self.cache.len() >= MAX_MEM_CACHE_ENTRIES {
                let to_drop: Vec<String> = self
                    .cache
                    .iter()
                    .take(MAX_MEM_CACHE_ENTRIES / 4)
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.cache.remove(&k);
                }
            }
        }
        self.cache.insert(
            ip,
            CachedIpLocation {
                info,
                expires_at: now + ttl,
            },
        );
    }

    /// Look up rich Go-compatible `IpLocationInfo` using in-memory cache -> SQLite `ip_location_cache`
    /// -> configured provider chain (`iphiofd` + `ip138` fallback). Never caches lookup failures.
    pub async fn lookup_info(&self, raw_ip: &str) -> Result<IpLocationInfo> {
        let ip = normalize_ip_input(raw_ip);
        let cfg = self.config();
        let mem_ttl = self.mem_cache_ttl(&cfg);

        if ip.is_empty() {
            return Ok(IpLocationInfo {
                provider: "none".into(),
                ip: String::new(),
                formatted: "未知位置".into(),
                queried_at: Utc::now().to_rfc3339(),
                ..Default::default()
            });
        }

        let now_instant = Instant::now();
        if let Some(hit) = self.cache.get(&ip)
            && hit.expires_at > now_instant
        {
            return Ok(hit.info.clone());
        }

        if is_private_or_loopback(&ip) {
            let info = IpLocationInfo {
                provider: "lan".into(),
                ip: ip.clone(),
                location: "LAN · Local · Local".into(),
                district: "Local".into(),
                street: String::new(),
                isp: "Private".into(),
                latitude: None,
                longitude: None,
                formatted: "内网/本地".into(),
                queried_at: Utc::now().to_rfc3339(),
            };
            self.insert_mem_cache(ip, info.clone(), mem_ttl);
            return Ok(info);
        }

        if ip.parse::<IpAddr>().is_err() {
            return Ok(IpLocationInfo {
                provider: "none".into(),
                ip,
                formatted: "未知位置".into(),
                queried_at: Utc::now().to_rfc3339(),
                ..Default::default()
            });
        }

        // Check SQLite cache using schema columns.
        let now_utc = Utc::now();
        if let Ok(Some((
            provider,
            location,
            district,
            street,
            isp,
            latitude,
            longitude,
            formatted,
            expires_at,
        ))) = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                String,
                String,
                Option<f64>,
                Option<f64>,
                String,
                String,
            ),
        >(
            r#"SELECT provider, location, district, street, isp, latitude, longitude, formatted, expires_at
               FROM ip_location_cache WHERE ip = ?"#,
        )
        .bind(&ip)
        .fetch_optional(self.store.pool())
        .await
            && parse_compat_timestamp(&expires_at).is_some_and(|exp| exp > now_utc)
        {
            let formatted = if !formatted.trim().is_empty() {
                formatted
            } else {
                format_go_location(&location, &district, &street, &isp)
            };
            let info = IpLocationInfo {
                provider,
                ip: ip.clone(),
                location,
                district,
                street,
                isp,
                latitude,
                longitude,
                formatted,
                queried_at: now_utc.to_rfc3339(),
            };
            self.insert_mem_cache(ip, info.clone(), mem_ttl);
            return Ok(info);
        }

        // Optional shared cloud IP cache lookup (`HEXGATE_CLOUD_URL`) BEFORE upstream providers.
        if let Some((ref cloud_url, ref cloud_key)) = self.resolve_cloud_config(&cfg)
            && let Ok(cloud_info) = self
                .fetch_cloud_cache(cloud_url, cloud_key.as_deref(), &ip)
                .await
            && !cloud_info.formatted.trim().is_empty()
            && cloud_info.formatted.trim() != "未知位置"
        {
            self.persist_cache_row(&ip, &cloud_info, &cfg, now_utc, true)
                .await;
            self.insert_mem_cache(ip, cloud_info.clone(), mem_ttl);
            return Ok(cloud_info);
        }

        // Provider chain:
        // - When `use_geocache` or `iphiofd_enabled` or `provider == iphiofd/hiofd`:
        //   try `iphiofd` first, fall back to `ip138`.
        // - Otherwise: try `ip138` first, fall back to `iphiofd`.
        let prefer_hiofd = cfg.use_geocache
            || cfg.iphiofd_enabled
            || matches!(
                cfg.provider.trim().to_ascii_lowercase().as_str(),
                "iphiofd" | "hiofd" | "geocache"
            );

        let remote = if prefer_hiofd {
            match self.fetch_iphiofd(&cfg, &ip).await {
                Ok(info) => Ok(info),
                Err(_) => self.fetch_ip138(&ip).await,
            }
        } else {
            match self.fetch_ip138(&ip).await {
                Ok(info) => Ok(info),
                Err(_) => self.fetch_iphiofd(&cfg, &ip).await,
            }
        };

        // NEVER cache lookup failures in SQLite or memory.
        match remote {
            Ok(info) => {
                self.persist_cache_row(&ip, &info, &cfg, now_utc, false)
                    .await;
                self.insert_mem_cache(ip, info.clone(), mem_ttl);
                self.spawn_cloud_report(&cfg, info.clone());
                Ok(info)
            }
            Err(_) => Ok(IpLocationInfo {
                provider: "none".into(),
                ip: ip.clone(),
                formatted: ip,
                queried_at: now_utc.to_rfc3339(),
                ..Default::default()
            }),
        }
    }

    async fn persist_cache_row(
        &self,
        ip: &str,
        info: &IpLocationInfo,
        cfg: &IpLocationConfig,
        now_utc: chrono::DateTime<Utc>,
        uploaded: bool,
    ) {
        let now_iso = now_utc.to_rfc3339();
        let uploaded_at: Option<String> = uploaded.then(|| now_iso.clone());
        let exp_iso =
            (now_utc + ChronoDuration::days(self.db_cache_ttl_days(cfg))).to_rfc3339();
        let _ = sqlx::query(
            r#"INSERT INTO ip_location_cache
               (ip, provider, location, district, street, isp, latitude, longitude,
                formatted, uploaded_at, expires_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(ip) DO UPDATE SET
                 provider = excluded.provider,
                 location = excluded.location,
                 district = excluded.district,
                 street = excluded.street,
                 isp = excluded.isp,
                 latitude = excluded.latitude,
                 longitude = excluded.longitude,
                 formatted = excluded.formatted,
                 uploaded_at = COALESCE(excluded.uploaded_at, ip_location_cache.uploaded_at),
                 expires_at = excluded.expires_at,
                 updated_at = excluded.updated_at"#,
        )
        .bind(ip)
        .bind(&info.provider)
        .bind(&info.location)
        .bind(&info.district)
        .bind(&info.street)
        .bind(&info.isp)
        .bind(info.latitude)
        .bind(info.longitude)
        .bind(&info.formatted)
        .bind(&uploaded_at)
        .bind(&exp_iso)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(self.store.pool())
        .await;
    }

    /// Look up IP from optional shared cloud cache (`GET {cloud_url}/api/ip/lookup?ip=...`).
    pub async fn fetch_cloud_cache(
        &self,
        cloud_url: &str,
        api_key: Option<&str>,
        ip: &str,
    ) -> Result<IpLocationInfo> {
        let url = format!(
            "{}/api/ip/lookup?ip={}",
            cloud_url.trim_end_matches('/'),
            urlencoding::encode(ip)
        );
        let resp = self
            .send_with_transient_retry(|| {
                let mut req = self.http_client().get(&url);
                if let Some(k) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
                    req = req.header("X-API-Key", k);
                }
                req
            })
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("cloud ip cache HTTP {}", resp.status()),
            });
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("cloud ip cache decode failed: {e}")))?;
        if !data.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(HexError::NotFound("cloud ip cache miss".into()));
        }
        let location = json_val_str(data.get("location"));
        let district = json_val_str(data.get("district"));
        let street = json_val_str(data.get("street"));
        let isp = json_val_str(data.get("isp"));
        let latitude = data
            .get("latitude")
            .and_then(|v| v.as_f64().or_else(|| parse_optional_f64(&json_val_str(Some(v)))));
        let longitude = data
            .get("longitude")
            .and_then(|v| v.as_f64().or_else(|| parse_optional_f64(&json_val_str(Some(v)))));
        let resolved_ip = json_val_str(data.get("ip"));
        let formatted = format_go_location(&location, &district, &street, &isp);
        Ok(IpLocationInfo {
            provider: "cloud".into(),
            ip: if resolved_ip.is_empty() {
                ip.to_owned()
            } else {
                resolved_ip
            },
            location,
            district,
            street,
            isp,
            latitude,
            longitude,
            formatted,
            queried_at: Utc::now().to_rfc3339(),
        })
    }

    fn spawn_cloud_report(&self, cfg: &IpLocationConfig, info: IpLocationInfo) {
        if info.ip.is_empty() || info.provider == "none" || info.provider == "cloud" {
            return;
        }
        let Some((cloud_url, api_key)) = self.resolve_cloud_config(cfg) else {
            return;
        };
        let now = Instant::now();
        if let Some(prev) = self.report_cooldown.get(&info.ip)
            && now.saturating_duration_since(*prev) < REPORT_COOLDOWN
        {
            return;
        }
        if self.report_cooldown.len() >= MAX_MEM_CACHE_ENTRIES {
            self.report_cooldown
                .retain(|_, ts| now.saturating_duration_since(*ts) < REPORT_COOLDOWN);
            if self.report_cooldown.len() >= MAX_MEM_CACHE_ENTRIES {
                self.report_cooldown.clear();
            }
        }
        self.report_cooldown.insert(info.ip.clone(), now);

        let http = self.http_client();
        let store = self.store.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let endpoint = format!("{}/api/ip/report", cloud_url.trim_end_matches('/'));
                let payload = serde_json::json!({
                    "ip": info.ip,
                    "location": info.location,
                    "district": info.district,
                    "street": info.street,
                    "isp": info.isp,
                    "latitude": info.latitude,
                    "longitude": info.longitude,
                    "provider": "Hexgate",
                    "hexgate_version": "Hexgate",
                });
                let mut req = http
                    .post(&endpoint)
                    .header("Content-Type", "application/json")
                    .json(&payload);
                if let Some(ref k) = api_key {
                    req = req.header("X-API-Key", k);
                }
                if let Ok(resp) = req.send().await
                    && resp.status().is_success()
                {
                    let now_iso = Utc::now().to_rfc3339();
                    let _ = sqlx::query(
                        "UPDATE ip_location_cache SET uploaded_at = ?, updated_at = ? WHERE ip = ?",
                    )
                    .bind(&now_iso)
                    .bind(&now_iso)
                    .bind(&info.ip)
                    .execute(store.pool())
                    .await;
                }
            });
        }
    }

    /// Execute an HTTP request with up to 2 transient retries (3 total attempts) and short backoff
    /// on network/timeout errors or 5xx/429 server responses.
    async fn send_with_transient_retry<F>(&self, mut build: F) -> Result<reqwest::Response>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let mut last_err: Option<HexError> = None;
        for attempt in 0..=DEFAULT_TRANSIENT_RETRIES {
            match build().send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if (status.is_server_error() || status.as_u16() == 429)
                        && attempt < DEFAULT_TRANSIENT_RETRIES
                    {
                        last_err = Some(HexError::Upstream {
                            code: status.as_u16() as i64,
                            message: format!("transient HTTP {status}"),
                        });
                    } else {
                        return Ok(resp);
                    }
                }
                Err(e) => {
                    last_err = Some(HexError::Network(format!("ip location request failed: {e}")));
                    if attempt >= DEFAULT_TRANSIENT_RETRIES {
                        break;
                    }
                }
            }
            if !self.retry_delay.is_zero() {
                tokio::time::sleep(self.retry_delay * (attempt as u32 + 1)).await;
            }
        }
        Err(last_err.unwrap_or_else(|| HexError::Network("ip location request failed".into())))
    }

    pub async fn lookup(&self, raw_ip: &str) -> Result<IpLocation> {
        let info = self.lookup_info(raw_ip).await?;
        Ok(info.to_ip_location())
    }

    /// Query Go-compatible `iphiofd` (`toola.hiofd.com`) endpoint with dynamic MD5 security fields.
    pub async fn fetch_iphiofd(
        &self,
        cfg: &IpLocationConfig,
        ip: &str,
    ) -> Result<IpLocationInfo> {
        let api_base = if cfg.iphiofd_url.trim().is_empty() {
            DEFAULT_HIOFD_API_URL.to_owned()
        } else {
            cfg.iphiofd_url.trim().trim_end_matches('/').to_owned()
        };
        let (k, t, x, r) = build_hiofd_security_fields(HIOFD_SERVICE_ID);
        let payload = serde_json::json!({
            "body": { "input": { "ip": ip } },
            "serviceId": HIOFD_SERVICE_ID,
            "key": HIOFD_KEY,
            "pwd": HIOFD_PWD,
            "k": k,
            "t": t,
            "x": x,
            "r": r,
        });
        let req_url = format!(
            "{api_base}?method={HIOFD_SERVICE_ID}&r={}",
            Utc::now().timestamp_millis()
        );
        let token = cfg.iphiofd_token.trim().to_owned();
        let resp = self
            .send_with_transient_retry(|| {
                let mut req = self
                    .http_client()
                    .post(&req_url)
                    .header("Content-Type", "application/json; charset=UTF-8")
                    .header("Referer", "https://tool.hiofd.com/ip/")
                    .header(
                        "User-Agent",
                        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.0.0 Safari/537.36",
                    )
                    .json(&payload);
                if !token.is_empty() {
                    req = req.header("X-API-Key", &token);
                }
                req
            })
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("iphiofd HTTP {}", resp.status()),
            });
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("iphiofd decode failed: {e}")))?;
        let result_code = data
            .get("resultCode")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(-1);
        if result_code != 0 {
            let msg = data
                .get("resultMessage")
                .and_then(|v| v.as_str())
                .unwrap_or("iphiofd lookup failed");
            return Err(HexError::Upstream {
                code: result_code,
                message: msg.to_owned(),
            });
        }
        let result_ip = json_val_str(data.get("ip"));
        if !result_ip.is_empty() && result_ip != ip {
            return Err(HexError::Upstream {
                code: 0,
                message: format!("iphiofd ip mismatch: input {ip}, got {result_ip}"),
            });
        }
        let country = json_val_str(data.get("country"));
        let province = json_val_str(data.get("province"));
        let city = json_val_str(data.get("city"));
        let location = [country, province, city]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let district = json_val_str(data.get("district"));
        let street = json_val_str(data.get("street"));
        let isp = json_val_str(data.get("isp"));
        let latitude = parse_optional_f64(&json_val_str(data.get("latitude")));
        let longitude = parse_optional_f64(&json_val_str(data.get("longitude")));
        let formatted = format_go_location(&location, &district, &street, &isp);
        Ok(IpLocationInfo {
            provider: "hiofd".into(),
            ip: if result_ip.is_empty() {
                ip.to_owned()
            } else {
                result_ip
            },
            location,
            district,
            street,
            isp,
            latitude,
            longitude,
            formatted,
            queried_at: Utc::now().to_rfc3339(),
        })
    }

    /// Query Go-compatible `ip138` (`ipshudi.com/{ip}.htm`) HTML table parser fallback.
    pub async fn fetch_ip138(&self, ip: &str) -> Result<IpLocationInfo> {
        let tpl = self
            .ip138_url_template
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| DEFAULT_IP138_URL_TEMPLATE.to_owned());
        let url = tpl.replace("{ip}", ip);
        let resp = self
            .send_with_transient_retry(|| {
                self.http_client()
                    .get(&url)
                    .header("DNT", "1")
                    .header(
                        "User-Agent",
                        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_14_2) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/71.0.3578.98 Safari/537.36",
                    )
            })
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("ip138 HTTP {}", resp.status()),
            });
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("ip138 read failed: {e}")))?;
        let slice = &bytes[..bytes.len().min(MAX_IP138_BODY_BYTES)];
        let html = String::from_utf8_lossy(slice);
        let (location, isp) = parse_ip138_html(&html);
        if location.is_empty() && isp.is_empty() {
            return Err(HexError::Parse("ip138 table yielded empty location".into()));
        }
        let formatted = format_go_location(&location, "", "", &isp);
        Ok(IpLocationInfo {
            provider: "ip138".into(),
            ip: ip.to_owned(),
            location,
            district: String::new(),
            street: String::new(),
            isp,
            latitude: None,
            longitude: None,
            formatted,
            queried_at: Utc::now().to_rfc3339(),
        })
    }
}

fn build_ip_http_client(timeout_seconds: u64, proxy_url: Option<&str>) -> reqwest::Client {
    let timeout = Duration::from_secs(if timeout_seconds == 0 {
        10
    } else {
        timeout_seconds.clamp(2, 60)
    });
    let mut builder = reqwest::Client::builder().timeout(timeout);
    if let Some(proxy_str) = proxy_url.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(proxy) = reqwest::Proxy::all(proxy_str)
    {
        builder = builder.proxy(proxy);
    }
    builder.build().unwrap_or_default()
}

fn extract_config_str(cfg: &IpLocationConfig, keys: &[&str]) -> Option<String> {
    let extra = serde_json::to_value(&cfg.extra).ok()?;
    let obj = extra.as_object()?;
    for &k in keys {
        if let Some(s) = obj
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

/// Build Go-identical `iphiofd` security fields `(k, t, x, r)`:
/// - `d`: 7 random alnum chars with `'3'`, `'k'`, `'p'` inserted at random indices
/// - `kPos`: decimal indices of `'3'`, `'k'`, `'p'` in `d`
/// - `k = d + rand(22)`
/// - `t = rand_digit + unix_ms + kPos + "135"`
/// - `r = rand(32)`
/// - `x = md5_hex(t + service_id + t + r + k) + rand(8)`
fn rand_hiofd_str(rng: &mut impl rand::Rng, n: usize) -> String {
    let mut s = String::with_capacity(n);
    for _ in 0..n {
        let idx = rng.gen_range(0..HIOFD_ALPHABET.len());
        s.push(HIOFD_ALPHABET[idx] as char);
    }
    s
}

pub fn build_hiofd_security_fields(service_id: &str) -> (String, String, String, String) {
    let mut rng = rand::thread_rng();

    let mut arr: Vec<u8> = rand_hiofd_str(&mut rng, 7).into_bytes();
    for ch in HIOFD_P_STR.bytes() {
        let idx = rng.gen_range(0..=arr.len());
        arr.insert(idx, ch);
    }
    let d = String::from_utf8(arr).unwrap_or_default();

    let mut k_pos = String::new();
    for ch in HIOFD_P_STR.chars() {
        if let Some(pos) = d.find(ch) {
            k_pos.push_str(&pos.to_string());
        }
    }

    let k = format!("{d}{}", rand_hiofd_str(&mut rng, 22));
    let j: u8 = rng.gen_range(0..10);
    let ts = Utc::now().timestamp_millis();
    let t = format!("{j}{ts}{k_pos}{HIOFD_TAIL}");
    let r = rand_hiofd_str(&mut rng, 32);

    let v = format!("{t}{service_id}{t}{r}{k}");
    let hash_hex = hex::encode(Md5::digest(v.as_bytes()));
    let x = format!("{hash_hex}{}", rand_hiofd_str(&mut rng, 8));

    (k, t, x, r)
}

/// Parse `ip138` (`ipshudi.com`) HTML `<table>` extracting `(location, isp)` and stripping noise.
pub fn parse_ip138_html(html: &str) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let Some(table_start) = lower.find("<table") else {
        return (String::new(), String::new());
    };
    let table_end = lower[table_start..]
        .find("</table>")
        .map(|off| table_start + off + "</table>".len())
        .unwrap_or(html.len());
    let table_html = &html[table_start..table_end];
    let table_lower = &lower[table_start..table_end];

    let mut values: HashMap<String, String> = HashMap::new();
    let mut cursor = 0usize;
    while let Some(rel_tr) = table_lower[cursor..].find("<tr") {
        let tr_start = cursor + rel_tr;
        let tr_end = table_lower[tr_start..]
            .find("</tr>")
            .map(|off| tr_start + off + 5)
            .unwrap_or(table_html.len());
        let row_html = &table_html[tr_start..tr_end];
        let row_lower = &table_lower[tr_start..tr_end];

        let cells = extract_html_cells(row_html, row_lower);
        if cells.len() >= 2 {
            let k = cells[0].trim().to_owned();
            let v = clean_ip138_value(&cells[1]);
            if !k.is_empty() {
                values.insert(k, v);
            }
        }
        cursor = tr_end;
    }

    let location = first_non_empty(&[
        values.get("归属地").map(String::as_str),
        values.get("归属地理位置").map(String::as_str),
        values.get("location").map(String::as_str),
        values.get("Location").map(String::as_str),
    ]);
    let isp = first_non_empty(&[
        values.get("运营商").map(String::as_str),
        values.get("isp").map(String::as_str),
        values.get("ISP").map(String::as_str),
    ]);
    (location, isp)
}

fn extract_html_cells(row_html: &str, row_lower: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut pos = 0usize;
    while pos < row_lower.len() {
        let next_td = row_lower[pos..].find("<td");
        let next_th = row_lower[pos..].find("<th");
        let (rel, close_tag) = match (next_td, next_th) {
            (Some(a), Some(b)) if a <= b => (a, "</td>"),
            (Some(_), Some(b)) => (b, "</th>"),
            (Some(a), None) => (a, "</td>"),
            (None, Some(b)) => (b, "</th>"),
            (None, None) => break,
        };
        let open_start = pos + rel;
        let Some(gt_rel) = row_lower[open_start..].find('>') else {
            break;
        };
        let content_start = open_start + gt_rel + 1;
        let content_end = row_lower[content_start..]
            .find(close_tag)
            .map(|off| content_start + off)
            .unwrap_or(row_html.len());
        let text = strip_html_tags(&row_html[content_start..content_end]);
        cells.push(text);
        pos = (content_end + close_tag.len()).min(row_html.len());
    }
    cells
}

fn strip_html_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"");
    decoded
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn clean_ip138_value(s: &str) -> String {
    let cleaned = s
        .replace("上报纠错", "")
        .replace("Ping", "")
        .replace("会员查看区县", "");
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn clean_location_noise(s: &str) -> String {
    s.replace("会员查看区县", "").trim().to_owned()
}

pub fn format_go_location(location: &str, district: &str, street: &str, isp: &str) -> String {
    let mut parts = Vec::new();
    let loc_clean = clean_location_noise(location).replace([' ', '·'], "");
    if !loc_clean.is_empty() {
        parts.push(loc_clean);
    }
    let dist_clean = clean_location_noise(district);
    if !dist_clean.is_empty() {
        parts.push(dist_clean);
    }
    let street_clean = clean_location_noise(street);
    if !street_clean.is_empty() {
        parts.push(street_clean);
    }
    let left = if parts.is_empty() {
        "未知位置".to_owned()
    } else {
        parts.join("·")
    };
    let isp_clean = clean_location_noise(isp);
    if !isp_clean.is_empty() {
        format!("{left} | {isp_clean}")
    } else {
        left
    }
}

fn json_val_str(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => s.trim().to_owned(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_optional_f64(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<f64>().ok()
}

fn first_non_empty(vals: &[Option<&str>]) -> String {
    for s in vals.iter().flatten() {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    String::new()
}

fn normalize_ip_input(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(stripped) = trimmed
        .strip_prefix("::ffff:")
        .or_else(|| trimmed.strip_prefix("::FFFF:"))
    {
        return stripped.to_owned();
    }
    trimmed.to_owned()
}

pub fn is_private_or_loopback(ip: &str) -> bool {
    let norm = normalize_ip_input(ip);
    let Ok(addr) = norm.parse::<IpAddr>() else {
        return norm.eq_ignore_ascii_case("localhost") || norm.is_empty();
    };
    match addr {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn format_location_label(country: &str, region: &str, city: &str, isp: &str) -> String {
    let parts: Vec<&str> = [country, region, city, isp]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        "未知".into()
    } else {
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hiofd_security_fields_match_go_md5_algorithm() {
        let (k, t, x, r) = build_hiofd_security_fields("IpQuery");
        assert_eq!(k.len(), 32, "d(10) + rand(22) = 32");
        assert_eq!(r.len(), 32);
        assert_eq!(x.len(), 40, "md5(32) + rand(8) = 40");
        assert!(t.ends_with("135"));

        // Recompute MD5 and verify exact prefix of x
        let v = format!("{t}IpQuery{t}{r}{k}");
        let expected_md5 = hex::encode(Md5::digest(v.as_bytes()));
        assert_eq!(&x[..32], expected_md5);
    }

    #[test]
    fn parses_ip138_html_table_and_strips_noise() {
        let html = r#"
        <html><body>
        <table>
          <tr><th>项目</th><th>值</th></tr>
          <tr><td>归属地</td><td><span>中国 广东 深圳 会员查看区县 上报纠错</span></td></tr>
          <tr><td>运营商</td><td>中国电信 Ping</td></tr>
        </table>
        </body></html>
        "#;
        let (loc, isp) = parse_ip138_html(html);
        assert_eq!(loc, "中国 广东 深圳");
        assert_eq!(isp, "中国电信");
        assert_eq!(format_go_location(&loc, "", "", &isp), "中国广东深圳 | 中国电信");
    }

    #[tokio::test]
    async fn d6_p2_2a_update_config_clears_proxy_and_rebuilds_direct_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let cfg_with_proxy: IpLocationConfig = serde_json::from_value(serde_json::json!({
            "proxy_url": "http://127.0.0.1:1"
        }))
        .unwrap();
        let svc = IpLocationService::new_with_config(db.store(), cfg_with_proxy)
            .with_retry_delay(Duration::from_millis(1));
        assert_eq!(
            svc.proxy_url.read().unwrap().as_deref(),
            Some("http://127.0.0.1:1")
        );

        // Hot-reload with proxy removed -> proxy_url MUST clear to None
        svc.update_config(IpLocationConfig::default());
        assert_eq!(svc.proxy_url.read().unwrap().as_deref(), None);

        // Also test explicit override followed by blank proxy_url in config -> cleared to None
        svc.update_config_with_proxy(IpLocationConfig::default(), Some("http://127.0.0.1:1"));
        assert_eq!(
            svc.proxy_url.read().unwrap().as_deref(),
            Some("http://127.0.0.1:1")
        );
        let cfg_blank_proxy: IpLocationConfig = serde_json::from_value(serde_json::json!({
            "proxy_url": "   "
        }))
        .unwrap();
        svc.update_config(cfg_blank_proxy);
        assert_eq!(svc.proxy_url.read().unwrap().as_deref(), None);

        // Verify the rebuilt client connects directly to a local mock server without using the dead proxy
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let html = "<table><tr><td>归属地</td><td>中国 上海</td></tr><tr><td>运营商</td><td>中国联通</td></tr></table>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        if let Ok(mut tpl) = svc.ip138_url_template.write() {
            *tpl = format!("http://{addr}/{{ip}}.htm");
        }
        let info = svc.fetch_ip138("8.8.8.8").await.unwrap();
        assert_eq!(info.location, "中国 上海");
        assert_eq!(info.isp, "中国联通");
        server.abort();
    }
}
