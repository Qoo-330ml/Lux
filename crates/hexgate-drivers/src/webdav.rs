use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, PluginInstanceConfig, Result, SpaceInfo, StorageDriver,
    UploadOutcome, VfsFile, VfsKind, normalize_cloud_path,
};
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::dual115::sort_rename_keys_deepest_first;
use crate::util::{
    TtlMap, build_http_client_with_proxy, escape_url_path_segments, extra_map_json,
    json_param_bool, parse_flexible_datetime, resolve_plugin_proxy_url, resolve_plugin_root_path,
    should_strip_auth, stream_file_body, validate_entry_name,
};

const WEBDAV_CACHE_TTL: Duration = Duration::from_secs(60);
const PROPFIND_REQUEST_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:displayname/>
    <D:getcontentlength/>
    <D:getlastmodified/>
    <D:resourcetype/>
    <D:getetag/>
  </D:prop>
</D:propfind>"#;

#[derive(Debug, Clone)]
pub struct WebDavConfig {
    pub name: String,
    pub base_url: String,
    pub root_path: String,
    pub username: String,
    pub password: String,
    pub token: String,
    pub stream_mode: String,
    pub insecure_tls: bool,
    pub proxy_url: String,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            base_url: String::new(),
            root_path: "/".to_owned(),
            username: String::new(),
            password: String::new(),
            token: String::new(),
            stream_mode: "auto".to_owned(),
            insecure_tls: false,
            proxy_url: String::new(),
        }
    }
}

impl WebDavConfig {
    /// Construct a `WebDavConfig` from a `PluginInstanceConfig` (honoring `insecure_tls`
    /// from either top-level or `extra.insecure_tls`, and optional `extra.proxy_url`).
    pub fn from_plugin_instance(inst: &PluginInstanceConfig) -> Self {
        let extra = extra_map_json(inst);
        let name = if inst.name.trim().is_empty() {
            inst.id.trim().to_owned()
        } else {
            inst.name.trim().to_owned()
        };
        Self {
            name,
            base_url: inst.base_url.trim().to_owned(),
            root_path: resolve_plugin_root_path(inst, &extra),
            username: inst.username.clone(),
            password: inst.password.clone(),
            token: inst.token.clone(),
            stream_mode: inst.stream_mode.clone(),
            insecure_tls: inst.insecure_tls || json_param_bool(&extra, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(&extra),
        }
    }

    pub fn with_proxy(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url.unwrap_or_default().trim().to_owned();
        self
    }

    pub fn with_proxy_fallback(mut self, proxy_url: Option<&str>) -> Self {
        if self.proxy_url.trim().is_empty()
            && let Some(p) = proxy_url.map(str::trim).filter(|s| !s.is_empty())
        {
            self.proxy_url = p.to_owned();
        }
        self
    }
}

/// WebDAV storage driver supporting Bearer/Basic auth, RFC 4918 PROPFIND (Depth 0/1) with
/// 200-status propstat filtering, MKCOL, MOVE, COPY, DELETE retry, safe redirects, and streaming PUT.
pub struct WebDavDriver {
    name: String,
    base_url: String,
    base_path: String,
    root_path: String,
    username: String,
    password: String,
    token: String,
    stream_mode: String,
    insecure_tls: bool,
    proxy_url: String,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    cache: TtlMap<String, VfsFile>,
}

impl WebDavDriver {
    /// Backward-compatible constructor matching existing `hexgate-server` call sites.
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self::new_with_config(WebDavConfig {
            name: name.into(),
            base_url: base_url.into(),
            username: username.into(),
            password: password.into(),
            ..Default::default()
        })
    }

    pub fn new_with_config(cfg: WebDavConfig) -> Self {
        let trimmed_base = cfg.base_url.trim().trim_end_matches('/').to_owned();
        let base_path = extract_url_path(&trimmed_base);
        let token = cfg.token.trim().to_owned();
        let has_auth = !token.is_empty() || !cfg.username.is_empty() || !cfg.password.is_empty();
        let stream_mode = match cfg.stream_mode.trim().to_ascii_lowercase().as_str() {
            "redirect" | "auto" if !has_auth => "redirect".to_owned(),
            _ => "proxy".to_owned(),
        };
        let proxy_url = cfg.proxy_url.trim().to_owned();
        // Use Policy::none() so we enforce WebDAV method preservation AND cross-origin /
        // HTTPS->HTTP Authorization stripping deterministically!
        let http = build_http_client_with_proxy(
            Some(Duration::from_secs(30)),
            cfg.insecure_tls,
            reqwest::redirect::Policy::none(),
            Some(proxy_url.as_str()),
        );
        let stream_http = build_http_client_with_proxy(
            None,
            cfg.insecure_tls,
            reqwest::redirect::Policy::none(),
            Some(proxy_url.as_str()),
        );
        Self {
            name: cfg.name,
            base_url: trimmed_base,
            base_path,
            root_path: normalize_cloud_path(&cfg.root_path),
            username: cfg.username,
            password: cfg.password,
            token,
            stream_mode,
            insecure_tls: cfg.insecure_tls,
            proxy_url,
            http,
            stream_http,
            cache: TtlMap::new(4096),
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = token.into().trim().to_owned();
        if !self.token.is_empty() {
            self.stream_mode = "proxy".to_owned();
        }
        self
    }

    pub fn with_root_path(mut self, root_path: impl Into<String>) -> Self {
        self.root_path = normalize_cloud_path(&root_path.into());
        self
    }

    pub fn with_stream_mode(mut self, mode: impl Into<String>) -> Self {
        let has_auth = self.auth_header().is_some();
        self.stream_mode = match mode.into().trim().to_ascii_lowercase().as_str() {
            "redirect" | "auto" if !has_auth => "redirect".to_owned(),
            _ => "proxy".to_owned(),
        };
        self
    }

    pub fn with_insecure_tls(mut self, insecure: bool) -> Self {
        self.insecure_tls = insecure;
        self.http = build_http_client_with_proxy(
            Some(Duration::from_secs(30)),
            insecure,
            reqwest::redirect::Policy::none(),
            Some(self.proxy_url.as_str()),
        );
        self.stream_http = build_http_client_with_proxy(
            None,
            insecure,
            reqwest::redirect::Policy::none(),
            Some(self.proxy_url.as_str()),
        );
        self
    }

    pub fn stream_mode(&self) -> &str {
        &self.stream_mode
    }

    pub fn insecure_tls(&self) -> bool {
        self.insecure_tls
    }

    /// Full DAV path prefix combining `base_path` and `root_path` (e.g., `"/dav/media"` or `"/"`).
    fn full_dav_prefix(&self) -> String {
        let mut parts = Vec::new();
        for p in [&self.base_path, &self.root_path] {
            let trimmed = p.trim_matches('/');
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    fn url_for_path_with_slash(&self, path: &str, trailing_slash: bool) -> String {
        let rel = normalize_cloud_path(path);
        let joined_rel = if self.root_path == "/" {
            rel
        } else if rel == "/" {
            self.root_path.clone()
        } else {
            format!("{}{rel}", self.root_path)
        };
        let encoded = escape_url_path_segments(&joined_rel);
        let mut out = if encoded == "/" {
            format!("{}/", self.base_url)
        } else {
            format!("{}{encoded}", self.base_url)
        };
        if trailing_slash && !out.ends_with('/') {
            out.push('/');
        }
        out
    }

    /// Bearer token takes priority over Basic auth (matching Go `drivers/webdav/driver.go`).
    fn auth_header(&self) -> Option<String> {
        if !self.token.is_empty() {
            return Some(format!("Bearer {}", self.token));
        }
        if self.username.is_empty() && self.password.is_empty() {
            return None;
        }
        let raw = format!("{}:{}", self.username, self.password);
        Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw)
        ))
    }

    /// Send a WebDAV request with safe redirect handling (max 10 hops):
    /// - Never downgrades non-GET/HEAD methods on 301/302/303 (returns response directly).
    /// - Strips `Authorization` on cross-origin or HTTPS -> HTTP downgrade redirects.
    async fn send_safe(
        &self,
        method: reqwest::Method,
        initial_url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<reqwest::Response> {
        let orig_parsed = reqwest::Url::parse(initial_url).map_err(|e| {
            HexError::InvalidInput(format!("invalid webdav url {initial_url}: {e}"))
        })?;
        let mut cur_url = orig_parsed.clone();
        let mut include_auth = true;

        for hop in 0..10 {
            let mut req = self.http.request(method.clone(), cur_url.clone());
            if include_auth && let Some(auth) = self.auth_header() {
                req = req.header("Authorization", auth);
            }
            for (k, v) in extra_headers {
                req = req.header(*k, *v);
            }
            if let Some(b) = body {
                req = req.body(b.to_vec());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("webdav {method} {cur_url}: {e}")))?;
            let status = resp.status().as_u16();
            let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
            if !is_redirect {
                return Ok(resp);
            }
            // Never downgrade WebDAV methods (PROPFIND/DELETE/MKCOL/MOVE/COPY/PUT) on 301/302/303
            let is_get_or_head = method == reqwest::Method::GET || method == reqwest::Method::HEAD;
            if !is_get_or_head && matches!(status, 301..=303) {
                return Ok(resp);
            }
            let Some(loc) = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(resp);
            };
            let next_url = cur_url
                .join(loc)
                .map_err(|e| HexError::Network(format!("webdav redirect url: {e}")))?;
            if should_strip_auth(&orig_parsed, &next_url) {
                include_auth = false;
            }
            cur_url = next_url;
            if hop == 9 {
                return Err(HexError::Network(
                    "webdav stopped after 10 redirects".into(),
                ));
            }
        }
        Err(HexError::Network("webdav redirect loop".into()))
    }

    async fn propfind(&self, clean_path: &str, depth: &str) -> Result<Vec<VfsFile>> {
        let norm = normalize_cloud_path(clean_path);
        let trailing_slash = depth == "1" || norm == "/";
        let url = self.url_for_path_with_slash(&norm, trailing_slash);
        let method = reqwest::Method::from_bytes(b"PROPFIND").unwrap();
        let resp = self
            .send_safe(
                method,
                &url,
                &[
                    ("Depth", depth),
                    ("Content-Type", "application/xml; charset=utf-8"),
                ],
                Some(PROPFIND_REQUEST_BODY.as_bytes()),
            )
            .await?;
        let status = resp.status().as_u16();
        if status != 207 && status != 200 {
            return Err(map_webdav_status("PROPFIND", &norm, status));
        }
        let xml = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        parse_propfind_entries(&xml, &self.full_dav_prefix())
    }

    async fn stat_by_path(&self, path: &str) -> Result<VfsFile> {
        let target = normalize_cloud_path(path);
        if let Some(cached) = self.cache.get(&target) {
            return Ok(cached);
        }
        let entries = self.propfind(&target, "0").await?;
        for entry in entries {
            if entry.path == target {
                self.cache.insert(target, entry.clone(), WEBDAV_CACHE_TTL);
                return Ok(entry);
            }
        }
        Err(HexError::NotFound(format!(
            "webdav path not found: {target}"
        )))
    }

    async fn is_dir_hint(&self, path: &str) -> bool {
        let target = normalize_cloud_path(path);
        if target == "/" {
            return true;
        }
        if let Some(cached) = self.cache.get(&target) {
            return cached.is_dir;
        }
        self.stat_by_path(&target)
            .await
            .map(|e| e.is_dir)
            .unwrap_or(false)
    }

    async fn move_or_copy(&self, method_name: &[u8], src_path: &str, dst_path: &str) -> Result<()> {
        let src = normalize_cloud_path(src_path);
        let dst = normalize_cloud_path(dst_path);
        if src == dst {
            return Ok(());
        }
        let is_dir = self.is_dir_hint(&src).await;
        let src_url = self.url_for_path_with_slash(&src, is_dir);
        let dst_url = self.url_for_path_with_slash(&dst, is_dir);
        let method = reqwest::Method::from_bytes(method_name).unwrap();
        let resp = self
            .send_safe(
                method,
                &src_url,
                &[("Destination", &dst_url), ("Overwrite", "T")],
                None,
            )
            .await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let op = String::from_utf8_lossy(method_name);
            return Err(map_webdav_status(&op, &format!("{src} -> {dst}"), status));
        }
        self.cache.clear();
        Ok(())
    }

    async fn delete_once(&self, target: &str, trailing_slash: bool) -> Result<u16> {
        let url = self.url_for_path_with_slash(target, trailing_slash);
        let resp = self
            .send_safe(reqwest::Method::DELETE, &url, &[], None)
            .await?;
        Ok(resp.status().as_u16())
    }
}

/// Public helper checking whether `Authorization` must be stripped on redirect.
pub fn should_strip_auth_on_redirect(orig_url: &str, target_url: &str) -> bool {
    let (Ok(a), Ok(b)) = (
        reqwest::Url::parse(orig_url),
        reqwest::Url::parse(target_url),
    ) else {
        return true;
    };
    should_strip_auth(&a, &b)
}

fn extract_url_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        return normalize_cloud_path(parsed.path());
    }
    if let Some(after_scheme) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        match after_scheme.find('/') {
            Some(idx) => normalize_cloud_path(&after_scheme[idx..]),
            None => "/".to_owned(),
        }
    } else if trimmed.is_empty() {
        "/".to_owned()
    } else {
        normalize_cloud_path(trimmed)
    }
}

/// Parse WebDAV `<multistatus>` XML response into child `VfsFile` entries (excluding `parent_path` & `/`).
pub fn parse_propfind_xml(xml: &str, parent_path: &str) -> Result<Vec<VfsFile>> {
    parse_propfind_xml_with_base(xml, parent_path, "")
}

/// Parse WebDAV `<multistatus>` XML response stripping an optional `base_path` prefix (e.g. `"/dav"`),
/// excluding the self directory entry (`parent_path` / `"/"`).
pub fn parse_propfind_xml_with_base(
    xml: &str,
    parent_path: &str,
    base_path: &str,
) -> Result<Vec<VfsFile>> {
    let norm_parent = normalize_cloud_path(parent_path);
    let entries = parse_propfind_entries(xml, base_path)?;
    Ok(entries
        .into_iter()
        .filter(|e| e.path != norm_parent && e.path != "/")
        .collect())
}

/// Parse all valid (HTTP 200 propstat) entries from WebDAV `<multistatus>` XML, including self.
fn parse_propfind_entries(xml: &str, dav_prefix: &str) -> Result<Vec<VfsFile>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let norm_prefix = if dav_prefix.trim().is_empty() {
        "/".to_owned()
    } else {
        normalize_cloud_path(dav_prefix)
    };

    #[derive(Default)]
    struct PropBag {
        display_name: String,
        content_length: String,
        last_modified: String,
        etag: String,
        is_collection: bool,
        status: String,
    }

    let mut out = Vec::new();
    let mut in_response = false;
    let mut in_propstat = false;
    let mut cur_tag = String::new();
    let mut href = String::new();
    let mut cur_propstat = PropBag::default();
    let mut propstats: Vec<PropBag> = Vec::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = local_name(e.name().as_ref());
                if local.eq_ignore_ascii_case("response") {
                    in_response = true;
                    in_propstat = false;
                    href.clear();
                    propstats.clear();
                } else if in_response && local.eq_ignore_ascii_case("propstat") {
                    in_propstat = true;
                    cur_propstat = PropBag::default();
                } else if in_response {
                    if in_propstat && local.eq_ignore_ascii_case("collection") {
                        cur_propstat.is_collection = true;
                    }
                    cur_tag = local;
                }
            }
            Ok(Event::Empty(e)) => {
                let local = local_name(e.name().as_ref());
                if in_response && in_propstat && local.eq_ignore_ascii_case("collection") {
                    cur_propstat.is_collection = true;
                }
            }
            Ok(Event::Text(e)) => {
                if in_response {
                    let raw = e.decode().unwrap_or_default();
                    let txt = quick_xml::escape::unescape(&raw)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| raw.into_owned());
                    if !in_propstat && cur_tag.eq_ignore_ascii_case("href") {
                        href.push_str(&txt);
                    } else if in_propstat {
                        if cur_tag.eq_ignore_ascii_case("status") {
                            cur_propstat.status.push_str(&txt);
                        } else if cur_tag.eq_ignore_ascii_case("displayname") {
                            cur_propstat.display_name.push_str(&txt);
                        } else if cur_tag.eq_ignore_ascii_case("getcontentlength") {
                            cur_propstat.content_length.push_str(&txt);
                        } else if cur_tag.eq_ignore_ascii_case("getlastmodified") {
                            cur_propstat.last_modified.push_str(&txt);
                        } else if cur_tag.eq_ignore_ascii_case("getetag") {
                            cur_propstat.etag.push_str(&txt);
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let local = local_name(e.name().as_ref());
                if local.eq_ignore_ascii_case("propstat") && in_propstat {
                    propstats.push(std::mem::take(&mut cur_propstat));
                    in_propstat = false;
                } else if local.eq_ignore_ascii_case("response") && in_response {
                    in_response = false;
                    // Merge only HTTP 200 (or empty-status) propstat blocks!
                    let mut has_ok = false;
                    let mut merged = PropBag::default();
                    for ps in &propstats {
                        let st = ps.status.trim();
                        if !st.is_empty() && !st.contains(" 200") && !st.starts_with("200") {
                            continue;
                        }
                        has_ok = true;
                        if merged.display_name.is_empty() && !ps.display_name.trim().is_empty() {
                            merged.display_name = ps.display_name.trim().to_owned();
                        }
                        if merged.content_length.is_empty() && !ps.content_length.trim().is_empty()
                        {
                            merged.content_length = ps.content_length.trim().to_owned();
                        }
                        if merged.last_modified.is_empty() && !ps.last_modified.trim().is_empty() {
                            merged.last_modified = ps.last_modified.trim().to_owned();
                        }
                        if merged.etag.is_empty() && !ps.etag.trim().is_empty() {
                            merged.etag = ps.etag.trim().to_owned();
                        }
                        if ps.is_collection {
                            merged.is_collection = true;
                        }
                    }
                    if !has_ok {
                        cur_tag.clear();
                        continue;
                    }

                    let trimmed_href = href.trim();
                    let Some(rel_path) = extract_relative_dav_path(trimmed_href, &norm_prefix)
                    else {
                        cur_tag.clear();
                        continue;
                    };
                    let is_dir = merged.is_collection || trimmed_href.ends_with('/');
                    let size = if is_dir {
                        0
                    } else {
                        merged.content_length.trim().parse::<i64>().unwrap_or(0)
                    };
                    let name = if !merged.display_name.is_empty() {
                        merged.display_name
                    } else if rel_path == "/" {
                        "/".to_owned()
                    } else {
                        rel_path.rsplit('/').next().unwrap_or("").to_owned()
                    };
                    let parent_id = if rel_path == "/" {
                        "/".to_owned()
                    } else {
                        match rel_path.rsplit_once('/') {
                            Some(("", _)) | None => "/".to_owned(),
                            Some((p, _)) => p.to_owned(),
                        }
                    };
                    let etag = merged.etag.trim().trim_matches('"').to_owned();
                    let modified_at = parse_flexible_datetime(&merged.last_modified);

                    out.push(VfsFile {
                        id: rel_path.clone(),
                        parent_id,
                        name,
                        path: rel_path.clone(),
                        size,
                        is_dir,
                        pick_code: rel_path,
                        sha1: etag,
                        thumb_url: String::new(),
                        modified_at,
                    });
                }
                cur_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(HexError::Parse(format!("webdav xml parse: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

fn extract_relative_dav_path(href: &str, norm_prefix: &str) -> Option<String> {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_path = if let Ok(u) = reqwest::Url::parse(trimmed) {
        u.path().to_owned()
    } else {
        trimmed
            .split(['?', '#'])
            .next()
            .unwrap_or(trimmed)
            .to_owned()
    };
    // Perform a single percent-decode (do NOT double-unescape).
    let decoded = urlencoding::decode(&raw_path)
        .map(|c| c.into_owned())
        .unwrap_or(raw_path);
    let clean_raw = normalize_cloud_path(&decoded);
    if norm_prefix != "/" {
        if clean_raw == norm_prefix {
            return Some("/".to_owned());
        }
        let rest = clean_raw.strip_prefix(&format!("{norm_prefix}/"))?;
        return Some(normalize_cloud_path(&format!("/{rest}")));
    }
    Some(clean_raw)
}

fn local_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.rsplit(':').next().unwrap_or(&s).to_owned()
}

fn map_webdav_status(op: &str, target: &str, status: u16) -> HexError {
    match status {
        400 => HexError::InvalidInput(format!("webdav {op} bad request [{target}] ({status})")),
        401 | 403 => HexError::Auth(format!("webdav {op} auth failed [{target}] ({status})")),
        404 => HexError::NotFound(format!("webdav path not found: {target}")),
        429 => HexError::RateLimited(format!("webdav {op} rate limited [{target}] ({status})")),
        _ => HexError::Upstream {
            code: status as i64,
            message: format!("webdav {op} failed [{target}] (HTTP {status})"),
        },
    }
}

#[async_trait]
impl StorageDriver for WebDavDriver {
    fn kind(&self) -> VfsKind {
        VfsKind::WebDav
    }

    fn account_name(&self) -> &str {
        &self.name
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        self.stat_by_path(path).await
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let dir_path = normalize_cloud_path(dir_id);
        let entries = self.propfind(&dir_path, "1").await?;
        let mut out = Vec::new();
        for entry in entries {
            self.cache
                .insert(entry.path.clone(), entry.clone(), WEBDAV_CACHE_TTL);
            if entry.path != dir_path {
                out.push(entry);
            }
        }
        out.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        Ok(out)
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        _file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        let start = if dir_id.is_empty() || dir_id == "0" {
            normalize_cloud_path(root_path)
        } else {
            normalize_cloud_path(dir_id)
        };
        let mut queue = VecDeque::from([start]);
        let mut out = Vec::new();
        while let Some(dir) = queue.pop_front() {
            for entry in self.list_dir(&dir).await? {
                if entry.is_dir {
                    queue.push_back(entry.path);
                } else {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    }

    async fn resolve_download(&self, pick_code: &str, _user_agent: &str) -> Result<DownloadInfo> {
        let target = normalize_cloud_path(pick_code);
        let entry = self.stat_by_path(&target).await?;
        if entry.is_dir {
            return Err(HexError::InvalidInput(format!(
                "webdav target is a directory: {target}"
            )));
        }
        // Only attach genuine upstream Authorization header when credentials are configured;
        // do NOT inject bare User-Agent so unauthenticated WebDAV links can 302 directly.
        let mut headers = HashMap::new();
        if let Some(auth) = self.auth_header() {
            headers.insert("Authorization".into(), auth);
        }
        Ok(DownloadInfo {
            url: self.url_for_path_with_slash(&target, false),
            file_name: entry.name,
            file_size: entry.size,
            pick_code: target,
            headers,
        })
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let clean = validate_entry_name(name)?;
        let child = normalize_cloud_path(&format!("{}/{clean}", normalize_cloud_path(parent_id)));
        if let Some(existing) = self.cache.get(&child)
            && existing.is_dir
        {
            return Ok(child);
        }
        let method = reqwest::Method::from_bytes(b"MKCOL").unwrap();
        let url = self.url_for_path_with_slash(&child, true);
        let resp = self.send_safe(method, &url, &[], None).await?;
        let status = resp.status().as_u16();
        // RFC 4918: 201 Created, 405 Method Not Allowed when collection already exists
        if !matches!(status, 200 | 201 | 204 | 405) {
            return Err(map_webdav_status("MKCOL", &child, status));
        }
        self.cache.clear();
        Ok(child)
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let dst_dir = normalize_cloud_path(dst_dir_id);
        for raw in file_ids {
            let src = normalize_cloud_path(raw);
            if src == "/" {
                return Err(HexError::InvalidInput("cannot move root directory".into()));
            }
            let name = src.rsplit('/').next().unwrap_or("");
            let dst = normalize_cloud_path(&format!("{dst_dir}/{name}"));
            self.move_or_copy(b"MOVE", &src, &dst).await?;
        }
        Ok(())
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let dst_dir = normalize_cloud_path(dst_dir_id);
        for raw in file_ids {
            let src = normalize_cloud_path(raw);
            if src == "/" {
                return Err(HexError::InvalidInput("cannot copy root directory".into()));
            }
            let name = src.rsplit('/').next().unwrap_or("");
            let dst = normalize_cloud_path(&format!("{dst_dir}/{name}"));
            self.move_or_copy(b"COPY", &src, &dst).await?;
        }
        Ok(())
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        let ordered = sort_rename_keys_deepest_first(renames);
        for (old_path, new_name) in ordered {
            let src = normalize_cloud_path(&old_path);
            if src == "/" {
                return Err(HexError::InvalidInput(
                    "cannot rename root directory".into(),
                ));
            }
            let clean = validate_entry_name(&new_name)?;
            let parent = match src.rsplit_once('/') {
                Some(("", _)) | None => "/",
                Some((p, _)) => p,
            };
            let dst = normalize_cloud_path(&format!("{parent}/{clean}"));
            self.move_or_copy(b"MOVE", &src, &dst).await?;
        }
        Ok(())
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        let mut mutated = false;
        for raw in file_ids {
            let target = normalize_cloud_path(raw);
            if target == "/" {
                return Err(HexError::InvalidInput(
                    "refusing to delete root directory".into(),
                ));
            }
            let is_dir = self.is_dir_hint(&target).await;
            let mut status = self.delete_once(&target, is_dir).await?;
            // Retry with trailing slash when server requires collection slash (301/405/409).
            if !is_dir && matches!(status, 301 | 405 | 409) {
                status = self.delete_once(&target, true).await?;
            }
            if !matches!(status, 200 | 202 | 204 | 404) {
                if mutated {
                    self.cache.clear();
                }
                return Err(map_webdav_status("DELETE", &target, status));
            }
            mutated = true;
        }
        if mutated {
            self.cache.clear();
        }
        Ok(())
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        let clean = validate_entry_name(remote_name)?;
        let dst = normalize_cloud_path(&format!("{}/{clean}", normalize_cloud_path(remote_dir_id)));
        let initial_url = self.url_for_path_with_slash(&dst, false);
        let orig_parsed = reqwest::Url::parse(&initial_url).map_err(|e| {
            HexError::InvalidInput(format!("invalid webdav url {initial_url}: {e}"))
        })?;
        let mut cur_url = orig_parsed.clone();
        let mut include_auth = true;
        const MAX_UPLOAD_REDIRECTS: usize = 5;

        for hop in 0..=MAX_UPLOAD_REDIRECTS {
            let (body, size) = stream_file_body(local_path).await?;
            let mut req = self
                .stream_http
                .put(cur_url.clone())
                .header("Content-Length", size.to_string())
                .body(body);
            if include_auth && let Some(auth) = self.auth_header() {
                req = req.header("Authorization", auth);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("webdav PUT {dst}: {e}")))?;
            let status = resp.status().as_u16();
            if matches!(status, 307 | 308) {
                let Some(loc) = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(map_webdav_status("PUT", &dst, status));
                };
                if hop == MAX_UPLOAD_REDIRECTS {
                    return Err(HexError::Network(format!(
                        "webdav PUT {dst} stopped after {MAX_UPLOAD_REDIRECTS} redirects"
                    )));
                }
                let next_url = cur_url
                    .join(loc)
                    .map_err(|e| HexError::Network(format!("webdav redirect url: {e}")))?;
                if should_strip_auth(&orig_parsed, &next_url) {
                    include_auth = false;
                }
                cur_url = next_url;
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(map_webdav_status("PUT", &dst, status));
            }
            self.cache.clear();
            return Ok(UploadOutcome {
                rapid: false,
                file_name: clean,
                file_size: size as i64,
                sha1: String::new(),
                remote_dir_id: normalize_cloud_path(remote_dir_id),
                pick_code: Some(dst),
            });
        }
        Err(HexError::Network(format!("webdav PUT {dst} redirect loop")))
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        Ok(SpaceInfo::default())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::util::mock_http::{MockResponse, MockServer};

    #[test]
    fn parses_webdav_propfind_xml_filtering_non_200_propstats_and_metadata() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/Media/</D:href>
            <D:propstat>
              <D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/Media/Movie%202024.mkv</D:href>
            <D:propstat>
              <D:prop>
                <D:displayname>Movie 2024.mkv</D:displayname>
                <D:getcontentlength>4294967296</D:getcontentlength>
                <D:getlastmodified>Sat, 26 Dec 2026 01:02:03 GMT</D:getlastmodified>
                <D:getetag>"etag-999"</D:getetag>
                <D:resourcetype/>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
            <D:propstat>
              <D:prop><D:getcontentlength>9999999</D:getcontentlength><D:resourcetype><D:collection/></D:resourcetype></D:prop>
              <D:status>HTTP/1.1 404 Not Found</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/Media/Ghost.mkv</D:href>
            <D:propstat>
              <D:prop><D:getcontentlength>10</D:getcontentlength></D:prop>
              <D:status>HTTP/1.1 404 Not Found</D:status>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let items = parse_propfind_xml(xml, "/Media").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "Movie 2024.mkv");
        assert_eq!(items[0].size, 4_294_967_296);
        assert!(!items[0].is_dir);
        assert_eq!(items[0].sha1, "etag-999");
        assert!(items[0].modified_at.is_some());
    }

    #[test]
    fn parses_webdav_propfind_xml_at_root_and_with_base_prefix() {
        let root_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/</D:href>
            <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/Movies/</D:href>
            <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/Sample.mkv</D:href>
            <D:propstat><D:prop><D:getcontentlength>1024</D:getcontentlength><D:resourcetype/></D:prop></D:propstat>
          </D:response>
        </D:multistatus>"#;
        let root_items = parse_propfind_xml(root_xml, "/").unwrap();
        assert_eq!(root_items.len(), 2);
        assert_eq!(root_items[0].name, "Movies");
        assert!(root_items[0].is_dir);
        assert_eq!(root_items[1].name, "Sample.mkv");
        assert_eq!(root_items[1].size, 1024);

        let prefixed_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/dav/</D:href>
            <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/TV/</D:href>
            <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
          </D:response>
        </D:multistatus>"#;
        let prefixed_items = parse_propfind_xml_with_base(prefixed_xml, "/", "/dav").unwrap();
        assert_eq!(prefixed_items.len(), 1);
        assert_eq!(prefixed_items[0].path, "/TV");
    }

    #[test]
    fn redirect_strips_auth_on_cross_origin_and_https_downgrade() {
        assert!(!should_strip_auth_on_redirect(
            "https://dav.example.com/a",
            "https://dav.example.com/b"
        ));
        assert!(should_strip_auth_on_redirect(
            "https://dav.example.com/a",
            "https://other.example.com/b"
        ));
        assert!(should_strip_auth_on_redirect(
            "https://dav.example.com/a",
            "http://dav.example.com/b"
        ));
    }

    #[tokio::test]
    async fn bearer_priority_stat_resolve_copy_delete_301_retry_and_streaming_put() {
        let delete_calls = Arc::new(AtomicUsize::new(0));
        let uploaded = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let copy_dest = Arc::new(std::sync::Mutex::new(String::new()));
        let dc = delete_calls.clone();
        let up = uploaded.clone();
        let cd = copy_dest.clone();

        let server = MockServer::start(move |req| {
            // Bearer token must take priority over Basic username/password
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer secret-bearer")
            );
            match (req.method.as_str(), req.path.as_str()) {
                ("PROPFIND", "/dav/root/video.mkv") => MockResponse::text(
                    207,
                    "application/xml",
                    r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
                      <D:response>
                        <D:href>/dav/root/video.mkv</D:href>
                        <D:propstat>
                          <D:prop><D:displayname>video.mkv</D:displayname><D:getcontentlength>8192</D:getcontentlength><D:resourcetype/></D:prop>
                          <D:status>HTTP/1.1 200 OK</D:status>
                        </D:propstat>
                      </D:response>
                    </D:multistatus>"#,
                ),
                ("PROPFIND", "/dav/root/folder") | ("PROPFIND", "/dav/root/folder/") => {
                    MockResponse::text(
                        207,
                        "application/xml",
                        r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
                          <D:response>
                            <D:href>/dav/root/folder/</D:href>
                            <D:propstat>
                              <D:prop><D:displayname>folder</D:displayname><D:resourcetype><D:collection/></D:resourcetype></D:prop>
                              <D:status>HTTP/1.1 200 OK</D:status>
                            </D:propstat>
                          </D:response>
                        </D:multistatus>"#,
                    )
                }
                ("PROPFIND", "/dav/root/missing.mkv") => {
                    MockResponse::text(404, "text/plain", "not found")
                }
                ("PROPFIND", "/dav/root/dir-without-cache") => {
                    // Simulate unknown file status on initial stat -> 404 so is_dir_hint=false,
                    // triggering DELETE without slash -> 301 -> retry DELETE with trailing slash!
                    MockResponse::text(404, "text/plain", "not found")
                }
                ("DELETE", "/dav/root/dir-without-cache") => {
                    dc.fetch_add(1, Ordering::SeqCst);
                    MockResponse::text(301, "text/plain", "")
                        .with_header("Location", "/dav/root/dir-without-cache/")
                }
                ("DELETE", "/dav/root/dir-without-cache/") => {
                    dc.fetch_add(1, Ordering::SeqCst);
                    MockResponse::text(204, "text/plain", "")
                }
                ("COPY", "/dav/root/video.mkv") => {
                    if let Some(d) = req.headers.get("destination") {
                        *cd.lock().unwrap() = d.clone();
                    }
                    MockResponse::text(201, "text/plain", "")
                }
                ("PUT", "/dav/root/up.mkv") => {
                    up.lock().unwrap().extend_from_slice(&req.body);
                    MockResponse::text(201, "text/plain", "")
                }
                _ => MockResponse::text(404, "text/plain", "unexpected"),
            }
        })
        .await;

        let drv = WebDavDriver::new_with_config(WebDavConfig {
            name: "dav1".into(),
            base_url: format!("{}/dav", server.base_url),
            root_path: "/root".into(),
            username: "ignored_user".into(),
            password: "ignored_password".into(),
            token: "secret-bearer".into(),
            stream_mode: "redirect".into(),
            insecure_tls: false,
            ..Default::default()
        });
        // Auth configured -> stream_mode forced to proxy
        assert_eq!(drv.stream_mode(), "proxy");

        // 1. resolve_download validates via PROPFIND Depth: 0, returns real size & Bearer auth
        //    without injecting bare User-Agent.
        let dl = drv
            .resolve_download("/video.mkv", "PlayerUA")
            .await
            .unwrap();
        assert_eq!(dl.file_size, 8192);
        assert_eq!(dl.file_name, "video.mkv");
        assert_eq!(
            dl.headers.get("Authorization").map(String::as_str),
            Some("Bearer secret-bearer")
        );
        assert!(!dl.headers.contains_key("User-Agent"));
        assert!(dl.requires_proxy_headers());

        // 2. resolve_download fails on directory and 404
        assert!(drv.resolve_download("/folder", "").await.is_err());
        assert!(matches!(
            drv.resolve_download("/missing.mkv", "").await,
            Err(HexError::NotFound(_))
        ));

        // 3. COPY sends WebDAV COPY with Destination header
        drv.copy_files("/folder", &["/video.mkv".into()])
            .await
            .unwrap();
        assert!(
            copy_dest
                .lock()
                .unwrap()
                .ends_with("/dav/root/folder/video.mkv")
        );

        // 4. DELETE retries with trailing slash on 301
        drv.delete_files(&["/dir-without-cache".into()])
            .await
            .unwrap();
        assert_eq!(delete_calls.load(Ordering::SeqCst), 2);

        // 5. Streaming PUT uploads without full-file tokio::fs::read
        let tmp = tempfile::tempdir().unwrap();
        let fpath = tmp.path().join("up.mkv");
        let payload = b"webdav-streaming-put-payload";
        tokio::fs::write(&fpath, payload).await.unwrap();
        let out = drv.upload_file(&fpath, "/", "up.mkv").await.unwrap();
        assert_eq!(out.file_size, payload.len() as i64);
        assert_eq!(uploaded.lock().unwrap().as_slice(), payload);
    }

    #[tokio::test]
    async fn live_cross_origin_redirect_strips_authorization_header() {
        let target_saw_auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tsa = target_saw_auth.clone();
        let target_server = MockServer::start(move |req| {
            if req.headers.contains_key("authorization") {
                tsa.store(true, Ordering::SeqCst);
            }
            MockResponse::text(200, "text/plain", "ok")
        })
        .await;

        let target_url = format!("{}/final", target_server.base_url);
        let origin_server = MockServer::start(move |req| {
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer top-secret")
            );
            MockResponse::text(302, "text/plain", "").with_header("Location", target_url.clone())
        })
        .await;

        let drv = WebDavDriver::new_with_config(WebDavConfig {
            name: "dav-redir".into(),
            base_url: origin_server.base_url.clone(),
            token: "top-secret".into(),
            ..Default::default()
        });
        let resp = drv
            .send_safe(
                reqwest::Method::GET,
                &format!("{}/start", origin_server.base_url),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert!(!target_saw_auth.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn unauthenticated_webdav_returns_empty_headers_for_302_and_honors_insecure_tls() {
        let server = MockServer::start(|req| match req.method.as_str() {
            "PROPFIND" => MockResponse::text(
                207,
                "application/xml",
                r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">
                    <d:response>
                        <d:href>/dav/clip.mkv</d:href>
                        <d:propstat>
                            <d:prop><d:getcontentlength>4096</d:getcontentlength></d:prop>
                            <d:status>HTTP/1.1 200 OK</d:status>
                        </d:propstat>
                    </d:response>
                </d:multistatus>"#,
            ),
            _ => MockResponse::text(404, "text/plain", "not found"),
        })
        .await;

        let inst = PluginInstanceConfig {
            id: "dav-anon".into(),
            name: "AnonDAV".into(),
            base_url: format!("{}/dav", server.base_url),
            stream_mode: "auto".into(),
            insecure_tls: true,
            ..Default::default()
        };
        let cfg = WebDavConfig::from_plugin_instance(&inst);
        assert!(cfg.insecure_tls);
        let drv = WebDavDriver::new_with_config(cfg);
        assert!(drv.insecure_tls());
        assert_eq!(drv.stream_mode(), "redirect");

        let dl = drv
            .resolve_download("/clip.mkv", "Infuse/8.0")
            .await
            .unwrap();
        assert!(dl.headers.is_empty());
        assert!(!dl.requires_proxy_headers());
        assert!(!dl.requires_proxy_for_client_ua("Infuse/8.0"));
    }

    #[tokio::test]
    async fn upload_file_follows_307_308_redirects_reopens_stream_and_strips_cross_origin_auth() {
        // 1. Same-origin relative 307 -> 201 preserves Authorization and delivers full payload
        let same_origin_body = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sob = same_origin_body.clone();
        let same_origin_auth = Arc::new(std::sync::Mutex::new(None::<String>));
        let soa = same_origin_auth.clone();
        let same_server =
            MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
                ("PUT", "/dav/video.mkv") => MockResponse::text(307, "text/plain", "")
                    .with_header("Location", "/storage/final/video.mkv"),
                ("PUT", "/storage/final/video.mkv") => {
                    *soa.lock().unwrap() = req.headers.get("authorization").cloned();
                    sob.lock().unwrap().extend_from_slice(&req.body);
                    MockResponse::text(201, "text/plain", "")
                }
                _ => MockResponse::text(404, "text/plain", "unexpected"),
            })
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let fpath = tmp.path().join("video.mkv");
        let payload = b"webdav-redirected-upload-payload-bytes";
        tokio::fs::write(&fpath, payload).await.unwrap();

        let drv_same = WebDavDriver::new_with_config(WebDavConfig {
            name: "dav-307".into(),
            base_url: format!("{}/dav", same_server.base_url),
            token: "dav-secret".into(),
            ..Default::default()
        });
        let out = drv_same
            .upload_file(&fpath, "/", "video.mkv")
            .await
            .unwrap();
        assert_eq!(out.file_size, payload.len() as i64);
        assert_eq!(same_origin_body.lock().unwrap().as_slice(), payload);
        assert_eq!(
            same_origin_auth.lock().unwrap().as_deref(),
            Some("Bearer dav-secret")
        );

        // 2. Cross-origin 308 -> 201 strips Authorization header on target server
        let target_body = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let tb = target_body.clone();
        let target_saw_auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tsa = target_saw_auth.clone();
        let target_server = MockServer::start(move |req| {
            if req.headers.contains_key("authorization") {
                tsa.store(true, Ordering::SeqCst);
            }
            tb.lock().unwrap().extend_from_slice(&req.body);
            MockResponse::text(201, "text/plain", "")
        })
        .await;

        let target_put_url = format!("{}/bucket/video.mkv", target_server.base_url);
        let origin_server = MockServer::start(move |_req| {
            MockResponse::text(308, "text/plain", "")
                .with_header("Location", target_put_url.clone())
        })
        .await;

        let drv_cross = WebDavDriver::new_with_config(WebDavConfig {
            name: "dav-308-cross".into(),
            base_url: origin_server.base_url.clone(),
            token: "top-secret".into(),
            ..Default::default()
        });
        let out2 = drv_cross
            .upload_file(&fpath, "/", "video.mkv")
            .await
            .unwrap();
        assert_eq!(out2.file_size, payload.len() as i64);
        assert_eq!(target_body.lock().unwrap().as_slice(), payload);
        assert!(
            !target_saw_auth.load(Ordering::SeqCst),
            "cross-origin 308 upload redirect must strip Authorization"
        );
    }
}
