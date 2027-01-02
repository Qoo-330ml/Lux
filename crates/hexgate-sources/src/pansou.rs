//! PanSou multi-cloud share aggregator source (aligned with Go `sources/pansou/main.go`).

use std::collections::HashSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone as _, Utc};
use hexgate_core::{HexError, Result};
use hexgate_subscription::CandidateInput;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::bencode::extract_magnet_info_hash;
use crate::{
    DiagnoseCheck, ResourceSource, SearchQuery, SourceDiagnoseResult, SourceItem,
    SourceItemsResponse, configure_http_client,
};

fn re_pwd_param() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(?:password|pwd|code|receive_code)=([a-z0-9]{4,8})").unwrap())
}

fn re_pwd_fragment() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)#([a-z0-9]{4,8})(?:\s|$)").unwrap())
}

fn re_pwd_label() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:提取码|密码|访问码|pwd)\s*[:：]?\s*([a-z0-9]{4,8})").unwrap()
    })
}

fn re_archive_pwd() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:解压密码|解压码|压缩密码|unzip\s*(?:pwd|pass|password)?)\s*[:：]?\s*[a-z0-9]{4,8}")
            .unwrap()
    })
}

/// Configuration for a `PanSouSource` instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PanSouConfig {
    pub id: String,
    pub base_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub cloud_types: Vec<String>,
    #[serde(default)]
    pub feed_keywords: Vec<String>,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub timeout_sec: u64,
}

/// PanSou cloud-share aggregator source (supports custom `cloud_types`, dual auth headers,
/// POST->GET fallback on 404/405 with remembered `prefer_get`, multi-shape JSON decoding,
/// receive code cleanup excluding archive passwords, deduplication, `fetch_feed`, and `diagnose`).
pub struct PanSouSource {
    id: String,
    base_url: String,
    token: String,
    cloud_types: Vec<String>,
    feed_keywords: Vec<String>,
    http: reqwest::Client,
    prefer_get: AtomicBool,
}

impl PanSouSource {
    /// Backwards-compatible constructor.
    pub fn new(
        id: impl Into<String>,
        base_url: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        let http = configure_http_client(20, None, false, Some("Hexgate-Source-PanSou/0.1"), false)
            .unwrap_or_default();
        Self {
            id: id.into(),
            base_url: base_url.into().trim().trim_end_matches('/').to_owned(),
            token: token.into().trim().to_owned(),
            cloud_types: Vec::new(),
            feed_keywords: Vec::new(),
            http,
            prefer_get: AtomicBool::new(false),
        }
    }

    pub fn from_config(cfg: PanSouConfig) -> Result<Self> {
        let base_url = cfg.base_url.trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err(HexError::InvalidInput("PanSou 服务地址不能为空".into()));
        }
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| HexError::InvalidInput(format!("PanSou 服务地址无效: {e}")))?;
        if parsed.host_str().is_none() {
            return Err(HexError::InvalidInput(format!(
                "PanSou 服务地址无效: {base_url}"
            )));
        }
        let timeout = if cfg.timeout_sec == 0 {
            20
        } else {
            cfg.timeout_sec
        };
        let proxy = (!cfg.proxy_url.trim().is_empty()).then_some(cfg.proxy_url.as_str());
        let http = configure_http_client(
            timeout,
            proxy,
            cfg.insecure_tls,
            Some("Hexgate-Source-PanSou/0.1"),
            false,
        )?;
        let cloud_types = cfg
            .cloud_types
            .into_iter()
            .flat_map(|s| split_csv(&s))
            .map(|p| normalize_pansou_provider(&p))
            .filter(|p| !p.is_empty())
            .collect();
        let feed_keywords = cfg
            .feed_keywords
            .into_iter()
            .flat_map(|s| split_csv(&s))
            .collect();
        Ok(Self {
            id: if cfg.id.trim().is_empty() {
                "pansou".into()
            } else {
                cfg.id.trim().to_owned()
            },
            base_url,
            token: cfg.token.trim().to_owned(),
            cloud_types,
            feed_keywords,
            http,
            prefer_get: AtomicBool::new(false),
        })
    }

    pub fn prefers_get(&self) -> bool {
        self.prefer_get.load(Ordering::Relaxed)
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req = req.header("User-Agent", "Hexgate-Source-PanSou/0.1");
        if !self.token.is_empty() {
            req = req
                .bearer_auth(&self.token)
                .header("X-API-Key", &self.token);
        }
        req
    }

    async fn query_get(&self, kw: &str, providers: &[String]) -> Result<Vec<u8>> {
        let mut url = format!(
            "{}/api/search?kw={}&res=merge",
            self.base_url,
            urlencoding::encode(kw)
        );
        if !providers.is_empty() {
            url.push_str(&format!(
                "&cloud_types={}",
                urlencoding::encode(&providers.join(","))
            ));
        }
        let resp = self
            .apply_auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| HexError::Network(format!("请求 PanSou 失败: {e}")))?;
        let status = resp.status().as_u16();
        if status >= 400 {
            return Err(map_http_status_err(status));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| HexError::Network(e.to_string()))
    }

    async fn query_pansou(&self, kw: &str, providers: &[String]) -> Result<Vec<u8>> {
        if self.prefer_get.load(Ordering::Relaxed) {
            return self.query_get(kw, providers).await;
        }
        let endpoint = format!("{}/api/search", self.base_url);
        let mut body = json!({
            "kw": kw,
            "res": "merge",
            "src": "all",
        });
        if !providers.is_empty() {
            body["cloud_types"] = json!(providers);
        }
        let resp = self
            .apply_auth(self.http.post(&endpoint).json(&body))
            .send()
            .await
            .map_err(|e| HexError::Network(format!("请求 PanSou 失败: {e}")))?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return resp
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| HexError::Network(e.to_string()));
        }
        if status == 404 || status == 405 {
            let bytes = self.query_get(kw, providers).await?;
            self.prefer_get.store(true, Ordering::Relaxed);
            return Ok(bytes);
        }
        Err(map_http_status_err(status))
    }

    pub async fn search_items(
        &self,
        query: &SearchQuery,
        providers_override: &[String],
        limit: usize,
    ) -> Result<Vec<SourceItem>> {
        let mut kw = query.keyword.trim().to_owned();
        if kw.is_empty()
            && let Some(imdb) = &query.imdb_id
        {
            kw = imdb.trim().to_owned();
        }
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let raw_providers = if providers_override.is_empty() {
            &self.cloud_types
        } else {
            providers_override
        };
        let mut providers = Vec::new();
        let mut seen = HashSet::new();
        for p in raw_providers {
            let np = normalize_pansou_provider(p);
            if !np.is_empty() && seen.insert(np.clone()) {
                providers.push(np);
            }
        }
        let raw = self.query_pansou(&kw, &providers).await?;
        let mut items = parse_pansou_payload(&raw, &providers)?;
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }
}

fn map_http_status_err(status: u16) -> HexError {
    match status {
        401 | 403 => HexError::Auth(format!("PanSou 搜索鉴权失败 (HTTP {status})")),
        429 => HexError::RateLimited(format!("PanSou 搜索限流 (HTTP {status})")),
        404 => HexError::NotFound(format!("PanSou 搜索端点不存在 (HTTP {status})")),
        _ => HexError::upstream(format!("PanSou 搜索返回错误 (HTTP {status})")),
    }
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split([',', ';', '\n', '，'])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn normalize_pansou_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "115" | "115pan" | "115cdn" => "115".into(),
        "quark" | "夸克" => "quark".into(),
        "123" | "123pan" => "123".into(),
        "aliyun" | "alipan" | "aliyundrive" | "阿里" => "aliyun".into(),
        "baidu" | "baidupan" | "百度" => "baidu".into(),
        "uc" => "uc".into(),
        "xunlei" | "迅雷" => "xunlei".into(),
        "189" | "tianyi" | "天翼" => "189".into(),
        "139" | "mobile" | "移动" => "139".into(),
        "pikpak" => "pikpak".into(),
        "magnet" | "bt" => "magnet".into(),
        "ed2k" => "ed2k".into(),
        other => other.to_owned(),
    }
}

/// Classify a cloud/magnet/ed2k link into `(provider, source_kind)`.
pub fn classify_pansou_link(raw_url: &str, hint: &str) -> (String, String) {
    let u = raw_url.trim().to_ascii_lowercase();
    if u.starts_with("magnet:?") {
        return ("magnet".into(), "magnet".into());
    }
    if u.starts_with("ed2k://") {
        return ("ed2k".into(), "magnet".into());
    }
    if u.contains("115.com/s/") || u.contains("115cdn.com/s/") || u.contains("anxia.com/s/") {
        return ("115".into(), "cloud_share".into());
    }
    if u.contains("pan.quark.cn/s/") {
        return ("quark".into(), "cloud_share".into());
    }
    if u.contains("123pan.com/s/")
        || u.contains("123pan.cn/s/")
        || u.contains("123684.com/s/")
        || u.contains("123865.com/s/")
        || u.contains("123912.com/s/")
    {
        return ("123".into(), "cloud_share".into());
    }
    if u.contains("alipan.com/s/") || u.contains("aliyundrive.com/s/") {
        return ("aliyun".into(), "cloud_share".into());
    }
    if u.contains("pan.baidu.com/s/") {
        return ("baidu".into(), "cloud_share".into());
    }
    if u.contains("drive.uc.cn/s/") {
        return ("uc".into(), "cloud_share".into());
    }
    if u.contains("pan.xunlei.com/s/") {
        return ("xunlei".into(), "cloud_share".into());
    }
    if u.contains("cloud.189.cn/") {
        return ("189".into(), "cloud_share".into());
    }
    if u.contains("caiyun.139.com/") {
        return ("139".into(), "cloud_share".into());
    }
    if u.contains("mypikpak.com/s/") {
        return ("pikpak".into(), "cloud_share".into());
    }
    let norm = normalize_pansou_provider(hint);
    if norm == "magnet" || norm == "ed2k" {
        return (norm, "magnet".into());
    }
    if !norm.is_empty() {
        return (norm, "cloud_share".into());
    }
    (String::new(), String::new())
}

/// Extract receive code from URL query/fragment or note/title while stripping archive/unzip passwords.
pub fn extract_pansou_receive_code(raw_url: &str, note: &str, title: &str) -> String {
    if raw_url.contains('=')
        && let Some(c) = re_pwd_param().captures(raw_url)
    {
        return c[1].to_owned();
    }
    if raw_url.contains('#')
        && let Some(c) = re_pwd_fragment().captures(raw_url)
    {
        return c[1].to_owned();
    }
    let mut text = if note.is_empty() {
        title.to_owned()
    } else if title.is_empty() || title == note {
        note.to_owned()
    } else {
        format!("{note} {title}")
    };
    if text.is_empty() {
        return String::new();
    }
    if text.contains("解压") || text.contains("压缩") || text.to_ascii_lowercase().contains("unzip")
    {
        text = re_archive_pwd().replace_all(&text, " ").into_owned();
    }
    re_pwd_label()
        .captures(&text)
        .map(|c| c[1].to_owned())
        .unwrap_or_default()
}

fn flex_str(obj: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            let s = match v {
                Value::String(s) => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => String::new(),
            };
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}

fn flex_i64(obj: &Value, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            let n = match v {
                Value::Number(num) => num
                    .as_i64()
                    .or_else(|| num.as_f64().map(|f| f as i64))
                    .unwrap_or(0),
                Value::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
                    .unwrap_or(0),
                _ => 0,
            };
            if n > 0 {
                return n;
            }
        }
    }
    0
}

fn parse_flexible_time(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if s.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = s.parse::<i64>()
        && n > 0
    {
        return if n > 1_000_000_000_000 { n / 1000 } else { n };
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp();
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Utc.from_utc_datetime(&ndt).timestamp();
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && let Some(ndt) = d.and_hms_opt(0, 0, 0)
    {
        return Utc.from_utc_datetime(&ndt).timestamp();
    }
    0
}

fn hash_key(provider: &str, url: &str) -> String {
    let mut h = Sha256::new();
    h.update(provider.trim().as_bytes());
    h.update([0u8]);
    h.update(url.trim().as_bytes());
    h.update([0u8]);
    hex::encode(&h.finalize()[..12])
}

struct RawRecord {
    url: String,
    password: String,
    note: String,
    title: String,
    source: String,
    datetime: String,
    provider: String,
    size_bytes: i64,
}

fn item_to_record(obj: &Value, fallback_provider: &str) -> RawRecord {
    let prov = {
        let p = flex_str(obj, &["type", "cloud_type", "provider"]);
        if p.is_empty() {
            fallback_provider.to_owned()
        } else {
            p
        }
    };
    RawRecord {
        url: flex_str(obj, &["url", "link", "download_url"]),
        password: flex_str(obj, &["password", "pwd", "code", "receive_code"]),
        note: flex_str(obj, &["note", "title", "name"]),
        title: flex_str(obj, &["title", "name", "note"]),
        source: flex_str(obj, &["source", "channel", "site"]),
        datetime: flex_str(obj, &["datetime", "time", "created_at", "published_at"]),
        provider: prov,
        size_bytes: flex_i64(obj, &["size", "size_bytes"]),
    }
}

fn collect_results_array(arr: &[Value], out: &mut Vec<RawRecord>) {
    for obj in arr {
        if let Some(links) = obj.get("links").and_then(Value::as_array)
            && !links.is_empty()
        {
            let base_title = flex_str(obj, &["title", "note", "name"]);
            let base_time = flex_str(obj, &["datetime", "time", "published_at"]);
            let base_src = flex_str(obj, &["channel", "source"]);
            for link_obj in links {
                let mut rec = item_to_record(link_obj, "");
                if rec.title.is_empty() {
                    rec.title = base_title.clone();
                }
                if rec.note.is_empty() {
                    rec.note = base_title.clone();
                }
                if rec.datetime.is_empty() {
                    rec.datetime = base_time.clone();
                }
                if rec.source.is_empty() {
                    rec.source = base_src.clone();
                }
                if !rec.url.is_empty() {
                    out.push(rec);
                }
            }
            continue;
        }
        let rec = item_to_record(obj, "");
        if !rec.url.is_empty() {
            out.push(rec);
        }
    }
}

fn collect_merged_object(map: &serde_json::Map<String, Value>, out: &mut Vec<RawRecord>) {
    for (cloud_key, val) in map {
        if let Some(arr) = val.as_array() {
            for obj in arr {
                let rec = item_to_record(obj, cloud_key);
                if !rec.url.is_empty() {
                    out.push(rec);
                }
            }
        }
    }
}

/// Parse all PanSou JSON response shapes (`/data/merged_by_type`, `/data/results`,
/// top-level `merged_by_type`/`results`, `data: []`, nested `links[]`).
pub fn parse_pansou_payload(raw: &[u8], allow_providers: &[String]) -> Result<Vec<SourceItem>> {
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| HexError::Parse(format!("PanSou 返回非 JSON 响应: {e}")))?;

    let allowed: HashSet<String> = allow_providers
        .iter()
        .map(|p| normalize_pansou_provider(p))
        .filter(|p| !p.is_empty())
        .collect();

    let mut records = Vec::new();
    if let Some(data) = val.get("data") {
        if let Some(arr) = data.as_array() {
            collect_results_array(arr, &mut records);
        } else if let Some(obj) = data.as_object() {
            if let Some(merged) = obj.get("merged_by_type").and_then(Value::as_object) {
                collect_merged_object(merged, &mut records);
            }
            if let Some(results) = obj.get("results").and_then(Value::as_array) {
                collect_results_array(results, &mut records);
            }
        }
    }
    if let Some(merged) = val.get("merged_by_type").and_then(Value::as_object) {
        collect_merged_object(merged, &mut records);
    }
    if let Some(results) = val.get("results").and_then(Value::as_array) {
        collect_results_array(results, &mut records);
    }

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(records.len());
    for rec in records {
        let (provider, source_kind) = classify_pansou_link(&rec.url, &rec.provider);
        if provider.is_empty() {
            continue;
        }
        if !allowed.is_empty() && !allowed.contains(&provider) {
            continue;
        }
        let receive_code = if !rec.password.trim().is_empty() {
            rec.password.trim().to_owned()
        } else {
            extract_pansou_receive_code(&rec.url, &rec.note, &rec.title)
        };
        let title = if !rec.note.trim().is_empty() {
            rec.note.trim().to_owned()
        } else if !rec.title.trim().is_empty() {
            rec.title.trim().to_owned()
        } else {
            rec.url.clone()
        };
        let mut subtitle = rec.source.trim().to_owned();
        if !rec.title.is_empty() && !rec.note.is_empty() && rec.title != rec.note {
            if subtitle.is_empty() {
                subtitle = rec.title.clone();
            } else {
                subtitle = format!("{} · {subtitle}", rec.title);
            }
        }
        let ext_id = hash_key(&provider, &rec.url);
        if !seen.insert(ext_id.clone()) {
            continue;
        }

        let ed2k = if rec.url.to_ascii_lowercase().starts_with("ed2k://") {
            rec.url.clone()
        } else {
            String::new()
        };
        let info_hash = if source_kind == "magnet" {
            extract_magnet_info_hash(&rec.url).unwrap_or_default()
        } else {
            String::new()
        };

        out.push(SourceItem {
            external_id: ext_id,
            source_kind,
            provider,
            title,
            subtitle,
            download_url: rec.url,
            receive_code,
            ed2k,
            info_hash,
            size_bytes: rec.size_bytes,
            published_at: parse_flexible_time(&rec.datetime),
            ..Default::default()
        });
    }
    Ok(out)
}

#[async_trait]
impl ResourceSource for PanSouSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "pansou"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>> {
        let items = self.search_items(query, &[], 0).await?;
        Ok(items
            .into_iter()
            .map(|it| it.into_candidate_input_for(&self.id, "pansou"))
            .collect())
    }

    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let items = self.search_items(query, &[], 0).await?;
        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }

    async fn fetch_feed(&self, since_unix: i64, limit: usize) -> Result<SourceItemsResponse> {
        let default_kws = vec!["4K".to_owned(), "2160p".to_owned()];
        let keywords = if self.feed_keywords.is_empty() {
            &default_kws
        } else {
            &self.feed_keywords
        };
        let cap = if limit == 0 { 40 } else { limit };
        let per_kw = (cap / keywords.len()).max(10);

        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(cap);
        let mut warnings = Vec::new();

        for chunk in keywords.chunks(2) {
            let futs: Vec<_> = chunk
                .iter()
                .map(|kw| {
                    let q = SearchQuery {
                        keyword: kw.clone(),
                        ..Default::default()
                    };
                    async move { (kw.clone(), self.search_items(&q, &[], per_kw).await) }
                })
                .collect();
            let wave_res = futures_wave(futs).await;
            for (kw, res) in wave_res {
                match res {
                    Err(e) => warnings.push(format!("关键词 {kw:?} 拉取失败: {e}")),
                    Ok(items) => {
                        for item in items {
                            if since_unix > 0
                                && item.published_at > 0
                                && item.published_at < since_unix
                            {
                                continue;
                            }
                            if seen.insert(item.external_id.clone()) {
                                out.push(item);
                                if out.len() >= cap {
                                    return Ok(SourceItemsResponse {
                                        items: out,
                                        warnings,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        if out.is_empty() && warnings.len() == keywords.len() {
            return Err(HexError::upstream(format!(
                "PanSou 所有 Feed 关键词拉取均失败: {}",
                warnings.join("; ")
            )));
        }
        Ok(SourceItemsResponse {
            items: out,
            warnings,
        })
    }

    async fn diagnose(&self) -> Result<SourceDiagnoseResult> {
        let start = Instant::now();
        let mut checks = Vec::new();
        let health_url = format!("{}/api/health", self.base_url);
        if let Ok(resp) = self.apply_auth(self.http.get(&health_url)).send().await {
            let st = resp.status().as_u16();
            checks.push(DiagnoseCheck {
                name: "health".into(),
                ok: (200..300).contains(&st),
                message: format!("HTTP {st}"),
            });
        }
        let res = self
            .search_items(
                &SearchQuery {
                    keyword: "2024".into(),
                    ..Default::default()
                },
                &[],
                5,
            )
            .await;
        let latency_ms = start.elapsed().as_millis() as i64;
        match res {
            Ok(items) => {
                checks.push(DiagnoseCheck {
                    name: "search".into(),
                    ok: true,
                    message: format!("返回 {} 条样本", items.len()),
                });
                Ok(SourceDiagnoseResult {
                    ok: true,
                    latency_ms,
                    message: format!("PanSou 连通正常，样本 {} 条", items.len()),
                    sample_count: items.len(),
                    checks,
                })
            }
            Err(e) => {
                checks.push(DiagnoseCheck {
                    name: "search".into(),
                    ok: false,
                    message: e.to_string(),
                });
                Ok(SourceDiagnoseResult {
                    ok: false,
                    latency_ms,
                    message: format!("PanSou 搜索探活失败: {e}"),
                    sample_count: 0,
                    checks,
                })
            }
        }
    }
}

async fn futures_wave<T, F>(futs: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    let mut iter = futs.into_iter();
    match (iter.next(), iter.next()) {
        (Some(f1), Some(f2)) => {
            let (r1, r2) = tokio::join!(f1, f2);
            vec![r1, r2]
        }
        (Some(f1), None) => vec![f1.await],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_multi_shape_pansou_payloads_and_cleans_archive_passwords() {
        let raw = json!({
            "data": {
                "merged_by_type": {
                    "115": [
                        {
                            "url": "https://115cdn.com/s/sw3abc?password=abcd",
                            "note": "三体 4K 解压密码: 9999",
                            "size": "10737418240",
                            "datetime": "2025-04-01T12:00:00Z"
                        },
                        {
                            "url": "https://115cdn.com/s/sw3abc?password=abcd",
                            "note": "duplicate should be deduped"
                        }
                    ]
                },
                "results": [
                    {
                        "title": "沙丘2 2160p",
                        "channel": "movie_ch",
                        "datetime": "1743508800",
                        "links": [
                            {
                                "url": "https://pan.quark.cn/s/xyz987",
                                "note": "解压密码:1111 提取码: qwer",
                                "size_bytes": 5368709120_i64
                            },
                            {
                                "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Dune",
                                "type": "magnet"
                            }
                        ]
                    }
                ]
            }
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let items = parse_pansou_payload(&bytes, &[]).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].provider, "115");
        assert_eq!(items[0].receive_code, "abcd");
        assert_eq!(items[0].size_bytes, 10_737_418_240);
        assert!(items[0].published_at > 0);

        assert_eq!(items[1].provider, "quark");
        assert_eq!(items[1].receive_code, "qwer"); // archive pwd 1111 stripped!
        assert_eq!(items[1].size_bytes, 5_368_709_120);

        assert_eq!(items[2].provider, "magnet");
        assert_eq!(
            items[2].info_hash,
            "0123456789abcdef0123456789abcdef01234567"
        );
    }

    #[tokio::test]
    async fn falls_back_from_post_405_to_get_and_remembers_preference() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_methods.clone();

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                let method = first_line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                seen_clone.lock().unwrap().push(method.clone());

                if method == "POST" {
                    let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = r#"{"results":[{"url":"https://115cdn.com/s/sw3get1","title":"Test 4K","password":"1234"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let src = PanSouSource::new("ps1", format!("http://{addr}"), "secret-tok");
        assert!(!src.prefers_get());
        let first = src
            .search(&SearchQuery {
                keyword: "Test".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert!(src.prefers_get());

        // Second search must go directly to GET without another POST
        let second = src
            .search(&SearchQuery {
                keyword: "Test".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(*seen_methods.lock().unwrap(), vec!["POST", "GET", "GET"]);
    }

    #[tokio::test]
    async fn pansou_search_preserves_source_kind_published_at_and_instance_id() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = serde_json::json!({
                    "data": {
                        "results": [
                            {
                                "title": "Dune 2024 4K",
                                "datetime": "2025-04-01T12:00:00Z",
                                "links": [
                                    {
                                        "url": "https://115cdn.com/s/sw3keepkind?password=abcd",
                                        "note": "Dune 115"
                                    },
                                    {
                                        "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Dune",
                                        "type": "magnet",
                                        "note": "Dune Magnet"
                                    }
                                ]
                            }
                        ]
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let src = PanSouSource::new("ps-inst-42", format!("http://{addr}"), "");
        let cands = src
            .search(&SearchQuery {
                keyword: "Dune".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].source_instance_id, "ps-inst-42");
        assert_eq!(cands[0].source_kind, "cloud_share");
        assert!(!cands[0].published_at.is_empty());
        assert_eq!(cands[1].source_instance_id, "ps-inst-42");
        assert_eq!(cands[1].source_kind, "magnet");
        assert!(!cands[1].published_at.is_empty());
    }
}
