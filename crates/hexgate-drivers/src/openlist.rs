use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, PluginInstanceConfig, Result, SpaceInfo, StorageDriver,
    UploadOutcome, VfsFile, VfsKind, normalize_cloud_path,
};
use serde_json::{Value, json};

use crate::dual115::sort_rename_keys_deepest_first;
use crate::util::{
    TtlMap, build_http_client_with_proxy, escape_url_path_segments, extra_map_json,
    json_param_bool, parse_flexible_datetime, resolve_plugin_proxy_url, resolve_plugin_root_path,
    stream_file_body, validate_entry_name,
};

const OPENLIST_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct OpenListConfig {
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

impl Default for OpenListConfig {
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

impl OpenListConfig {
    /// Construct an `OpenListConfig` from a `PluginInstanceConfig` (honoring `insecure_tls`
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

/// OpenList / AList v3 REST API driver.
pub struct OpenListDriver {
    name: String,
    base_url: String,
    base_parsed: Option<reqwest::Url>,
    root_path: String,
    username: String,
    password: String,
    static_token: String,
    stream_mode: String,
    insecure_tls: bool,
    proxy_url: String,
    cached_token: RwLock<String>,
    login_lock: tokio::sync::Mutex<()>,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    cache: TtlMap<String, VfsFile>,
}

impl OpenListDriver {
    /// Backward-compatible constructor matching existing `hexgate-server` call sites.
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self::new_with_config(OpenListConfig {
            name: name.into(),
            base_url: base_url.into(),
            username: username.into(),
            password: password.into(),
            token: token.into(),
            ..Default::default()
        })
    }

    pub fn new_with_config(cfg: OpenListConfig) -> Self {
        let trimmed_base = cfg.base_url.trim().trim_end_matches('/').to_owned();
        let base_parsed = reqwest::Url::parse(&trimmed_base).ok();
        let stream_mode = match cfg.stream_mode.trim().to_ascii_lowercase().as_str() {
            "proxy" => "proxy".to_owned(),
            "redirect" => "redirect".to_owned(),
            _ => "auto".to_owned(),
        };
        let proxy_url = cfg.proxy_url.trim().to_owned();
        let http = build_http_client_with_proxy(
            Some(Duration::from_secs(30)),
            cfg.insecure_tls,
            reqwest::redirect::Policy::limited(10),
            Some(proxy_url.as_str()),
        );
        let stream_http = build_http_client_with_proxy(
            None,
            cfg.insecure_tls,
            reqwest::redirect::Policy::limited(10),
            Some(proxy_url.as_str()),
        );
        Self {
            name: cfg.name,
            base_url: trimmed_base,
            base_parsed,
            root_path: normalize_cloud_path(&cfg.root_path),
            username: cfg.username.trim().to_owned(),
            password: cfg.password,
            static_token: cfg.token.trim().to_owned(),
            stream_mode,
            insecure_tls: cfg.insecure_tls,
            proxy_url,
            cached_token: RwLock::new(String::new()),
            login_lock: tokio::sync::Mutex::new(()),
            http,
            stream_http,
            cache: TtlMap::new(4096),
        }
    }

    pub fn with_root_path(mut self, root_path: impl Into<String>) -> Self {
        self.root_path = normalize_cloud_path(&root_path.into());
        self
    }

    pub fn with_stream_mode(mut self, mode: impl Into<String>) -> Self {
        self.stream_mode = match mode.into().trim().to_ascii_lowercase().as_str() {
            "proxy" => "proxy".to_owned(),
            "redirect" => "redirect".to_owned(),
            _ => "auto".to_owned(),
        };
        self
    }

    pub fn with_insecure_tls(mut self, insecure: bool) -> Self {
        self.insecure_tls = insecure;
        self.http = build_http_client_with_proxy(
            Some(Duration::from_secs(30)),
            insecure,
            reqwest::redirect::Policy::limited(10),
            Some(self.proxy_url.as_str()),
        );
        self.stream_http = build_http_client_with_proxy(
            None,
            insecure,
            reqwest::redirect::Policy::limited(10),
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

    fn remote_path(&self, rel_path: &str) -> String {
        let rel = normalize_cloud_path(rel_path);
        if self.root_path == "/" {
            rel
        } else if rel == "/" {
            self.root_path.clone()
        } else {
            format!("{}{rel}", self.root_path)
        }
    }

    fn strip_root_prefix(&self, remote: &str) -> Option<String> {
        let clean = normalize_cloud_path(remote);
        if self.root_path == "/" {
            return Some(clean);
        }
        if clean == self.root_path {
            return Some("/".to_owned());
        }
        clean
            .strip_prefix(&format!("{}/", self.root_path))
            .map(|rest| normalize_cloud_path(&format!("/{rest}")))
    }

    fn can_relogin(&self) -> bool {
        self.static_token.is_empty() && !self.username.is_empty() && !self.password.is_empty()
    }

    async fn ensure_token(&self) -> Result<String> {
        if !self.static_token.is_empty() {
            return Ok(self.static_token.clone());
        }
        if let Ok(t) = self.cached_token.read()
            && !t.is_empty()
        {
            return Ok(t.clone());
        }
        if !self.can_relogin() {
            return Ok(String::new());
        }
        self.refresh_login_token("").await
    }

    fn invalidate_cached_token(&self, failed_token: &str) {
        if !self.static_token.is_empty() {
            return;
        }
        if let Ok(mut w) = self.cached_token.write()
            && (failed_token.is_empty() || w.as_str() == failed_token)
        {
            w.clear();
        }
    }

    async fn refresh_login_token(&self, failed_token: &str) -> Result<String> {
        let _guard = self.login_lock.lock().await;
        if let Ok(t) = self.cached_token.read()
            && !t.is_empty()
            && t.as_str() != failed_token
        {
            return Ok(t.clone());
        }
        if !self.can_relogin() {
            return Err(HexError::Auth(
                "openlist cannot relogin without username/password".into(),
            ));
        }

        let resp = self
            .http
            .post(format!("{}/api/auth/login", self.base_url))
            .json(&json!({ "username": self.username, "password": self.password }))
            .send()
            .await
            .map_err(|e| HexError::Network(format!("openlist login: {e}")))?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("openlist login HTTP {status}: {e}")))?;
        let code = val.get("code").and_then(Value::as_i64).unwrap_or(500);
        let tok = val
            .pointer("/data/token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if code != 200 || tok.is_empty() {
            let msg = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("login failed");
            return Err(HexError::Auth(format!(
                "openlist login failed ({code}): {msg}"
            )));
        }
        if let Ok(mut w) = self.cached_token.write() {
            *w = tok.clone();
        }
        Ok(tok)
    }

    async fn post_api(&self, endpoint: &str, body: Value) -> Result<Value> {
        for attempt in 0..2 {
            let tok = self.ensure_token().await?;
            let mut req = self
                .http
                .post(format!("{}{endpoint}", self.base_url))
                .json(&body);
            if !tok.is_empty() {
                req = req.header("Authorization", &tok);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("openlist {endpoint}: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;

            let val: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    if status.as_u16() == 401 {
                        self.invalidate_cached_token(&tok);
                        if attempt == 0 && self.can_relogin() {
                            self.refresh_login_token(&tok).await?;
                            continue;
                        }
                    }
                    if !status.is_success() {
                        return Err(map_openlist_code(
                            endpoint,
                            &format!("HTTP {status}"),
                            status.as_u16() as i64,
                        ));
                    }
                    return Err(HexError::Parse(format!("openlist {endpoint} json: {e}")));
                }
            };

            let code = val.get("code").and_then(Value::as_i64).unwrap_or(500);
            if (code == 401 || status.as_u16() == 401) && attempt == 0 && self.can_relogin() {
                self.invalidate_cached_token(&tok);
                self.refresh_login_token(&tok).await?;
                continue;
            }
            if code != 200 {
                let msg = val
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("openlist api error");
                return Err(map_openlist_code(endpoint, msg, code));
            }
            return Ok(val);
        }
        Err(HexError::Auth("openlist relogin retry exhausted".into()))
    }

    async fn fs_get(&self, rel_path: &str) -> Result<Value> {
        let val = self
            .post_api(
                "/api/fs/get",
                json!({
                    "path": self.remote_path(rel_path),
                    "password": "",
                }),
            )
            .await?;
        val.get("data")
            .cloned()
            .filter(|v| !v.is_null())
            .ok_or_else(|| HexError::NotFound(format!("openlist path not found: {rel_path}")))
    }

    async fn batch_transfer(
        &self,
        endpoint: &str,
        dst_dir_id: &str,
        file_ids: &[String],
    ) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let dst_rel = normalize_cloud_path(dst_dir_id);
        let mut by_src: HashMap<String, Vec<String>> = HashMap::new();
        let mut order = Vec::new();
        for raw in file_ids {
            let src = normalize_cloud_path(raw);
            if src == "/" {
                return Err(HexError::InvalidInput(
                    "cannot transfer root directory".into(),
                ));
            }
            let src_dir = parent_cloud_path(&src);
            let name = basename_cloud_path(&src);
            if !by_src.contains_key(&src_dir) {
                order.push(src_dir.clone());
            }
            by_src.entry(src_dir).or_default().push(name);
        }
        let mut mutated = false;
        for src_dir in order {
            if src_dir == dst_rel {
                continue;
            }
            let names = by_src.remove(&src_dir).unwrap_or_default();
            if names.is_empty() {
                continue;
            }
            if let Err(e) = self
                .post_api(
                    endpoint,
                    json!({
                        "src_dir": self.remote_path(&src_dir),
                        "dst_dir": self.remote_path(&dst_rel),
                        "names": names,
                    }),
                )
                .await
            {
                if mutated {
                    self.cache.clear();
                }
                return Err(e);
            }
            mutated = true;
        }
        if mutated {
            self.cache.clear();
        }
        Ok(())
    }

    /// Search files via `POST /api/fs/search` (paginated up to 5 pages of 100).
    pub async fn search_files(&self, keyword: &str, dir_path: &str) -> Result<Vec<VfsFile>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let parent_rel = normalize_cloud_path(dir_path);
        const PER_PAGE: usize = 100;
        let mut out = Vec::new();
        for page in 1..=5usize {
            let val = self
                .post_api(
                    "/api/fs/search",
                    json!({
                        "parent": self.remote_path(&parent_rel),
                        "keywords": kw,
                        "page": page,
                        "per_page": PER_PAGE,
                    }),
                )
                .await?;
            let arr = val
                .pointer("/data/content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let got = arr.len();
            let total = val
                .pointer("/data/total")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            for item in arr {
                let raw_parent = item.get("parent").and_then(Value::as_str).unwrap_or("/");
                let Some(rel_parent) = self.strip_root_prefix(raw_parent) else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let is_dir = item.get("is_dir").and_then(Value::as_bool).unwrap_or(false);
                let size = item.get("size").and_then(Value::as_i64).unwrap_or(0);
                let rel_path = normalize_cloud_path(&format!("{rel_parent}/{name}"));
                out.push(VfsFile {
                    id: rel_path.clone(),
                    parent_id: rel_parent,
                    name,
                    path: rel_path.clone(),
                    size: if is_dir { 0 } else { size },
                    is_dir,
                    pick_code: rel_path,
                    ..Default::default()
                });
            }
            if got < PER_PAGE || (total > 0 && page * PER_PAGE >= total) {
                break;
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl StorageDriver for OpenListDriver {
    fn kind(&self) -> VfsKind {
        VfsKind::OpenList
    }

    fn account_name(&self) -> &str {
        &self.name
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        let rel = normalize_cloud_path(path);
        if let Some(cached) = self.cache.get(&rel) {
            return Ok(cached);
        }
        let data = self.fs_get(&rel).await?;
        let entry = parse_openlist_item(&data, &parent_cloud_path(&rel), &rel);
        self.cache.insert(rel, entry.clone(), OPENLIST_CACHE_TTL);
        Ok(entry)
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let rel = normalize_cloud_path(dir_id);
        let val = self
            .post_api(
                "/api/fs/list",
                json!({
                    "path": self.remote_path(&rel),
                    "password": "",
                    "page": 1,
                    "per_page": 0,
                    "refresh": false,
                }),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.pointer("/data/content").and_then(Value::as_array) {
            for item in arr {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let child_rel = normalize_cloud_path(&format!("{rel}/{name}"));
                let entry = parse_openlist_item(item, &rel, &child_rel);
                self.cache
                    .insert(child_rel, entry.clone(), OPENLIST_CACHE_TTL);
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

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        let rel_parent = normalize_cloud_path(parent_dir_id);
        if let Ok(items) = self.search_files(name, &rel_parent).await
            && let Some(found) = items.into_iter().find(|e| {
                !e.is_dir && e.name.eq_ignore_ascii_case(name) && e.parent_id == rel_parent
            })
        {
            return Ok(Some(found));
        }
        let entries = self.list_dir(&rel_parent).await?;
        Ok(entries
            .into_iter()
            .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)))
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
        let rel = normalize_cloud_path(pick_code);
        let data = self.fs_get(&rel).await?;
        if data.get("is_dir").and_then(Value::as_bool).unwrap_or(false) {
            return Err(HexError::InvalidInput(format!(
                "openlist target is a directory: {rel}"
            )));
        }

        // Parse optional `data.header` (object or ignored string `""` / null).
        // Only preserve genuine upstream headers returned by OpenList (e.g. Referer / pinned UA /
        // Authorization); do NOT stuff the caller's bare User-Agent so clean 302 links stay direct.
        let mut headers = HashMap::new();
        if let Some(obj) = data.get("header").and_then(Value::as_object) {
            for (k, v) in obj {
                let kt = k.trim();
                let vt = v.as_str().unwrap_or("").trim();
                if !kt.is_empty() && !vt.is_empty() {
                    headers.insert(kt.to_owned(), vt.to_owned());
                }
            }
        }

        let mut raw_url = data
            .get("raw_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if !raw_url.is_empty()
            && let Some(ref base) = self.base_parsed
            && reqwest::Url::parse(&raw_url).is_err()
            && let Ok(joined) = base.join(&raw_url)
        {
            raw_url = joined.to_string();
        }
        if raw_url.is_empty() {
            let remote = self.remote_path(&rel);
            raw_url = format!("{}/d{}", self.base_url, escape_url_path_segments(&remote));
            let sign = data
                .get("sign")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !sign.is_empty() {
                raw_url.push_str("?sign=");
                raw_url.push_str(urlencoding::encode(sign).as_ref());
            }
        }

        Ok(DownloadInfo {
            url: raw_url,
            file_name: data
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            file_size: data.get("size").and_then(Value::as_i64).unwrap_or(0),
            pick_code: rel,
            headers,
        })
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let clean = validate_entry_name(name)?;
        let rel = normalize_cloud_path(&format!("{}/{clean}", normalize_cloud_path(parent_id)));
        self.post_api("/api/fs/mkdir", json!({ "path": self.remote_path(&rel) }))
            .await?;
        self.cache.clear();
        Ok(rel)
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        self.batch_transfer("/api/fs/move", dst_dir_id, file_ids)
            .await
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        self.batch_transfer("/api/fs/copy", dst_dir_id, file_ids)
            .await
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        let ordered = sort_rename_keys_deepest_first(renames);
        for (raw_path, new_name) in ordered {
            let src = normalize_cloud_path(&raw_path);
            if src == "/" {
                return Err(HexError::InvalidInput(
                    "cannot rename root directory".into(),
                ));
            }
            let clean = validate_entry_name(&new_name)?;
            if basename_cloud_path(&src) == clean {
                continue;
            }
            self.post_api(
                "/api/fs/rename",
                json!({
                    "path": self.remote_path(&src),
                    "name": clean,
                }),
            )
            .await?;
        }
        self.cache.clear();
        Ok(())
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut by_dir: HashMap<String, Vec<String>> = HashMap::new();
        let mut order = Vec::new();
        for raw in file_ids {
            let target = normalize_cloud_path(raw);
            if target == "/" {
                return Err(HexError::InvalidInput(
                    "refusing to delete root directory".into(),
                ));
            }
            let dir = parent_cloud_path(&target);
            if !by_dir.contains_key(&dir) {
                order.push(dir.clone());
            }
            by_dir
                .entry(dir)
                .or_default()
                .push(basename_cloud_path(&target));
        }
        let mut mutated = false;
        for dir in order {
            let names = by_dir.remove(&dir).unwrap_or_default();
            if let Err(e) = self
                .post_api(
                    "/api/fs/remove",
                    json!({ "dir": self.remote_path(&dir), "names": names }),
                )
                .await
            {
                if mutated {
                    self.cache.clear();
                }
                return Err(e);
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
        let rel = normalize_cloud_path(&format!("{}/{clean}", normalize_cloud_path(remote_dir_id)));
        let remote = self.remote_path(&rel);
        let encoded_path = escape_url_path_segments(&remote);

        for attempt in 0..2 {
            let tok = self.ensure_token().await?;
            let (body, size) = stream_file_body(local_path).await?;
            let mut req = self
                .stream_http
                .put(format!("{}/api/fs/put", self.base_url))
                .header("File-Path", &encoded_path)
                .header("Content-Length", size.to_string())
                .body(body);
            if !tok.is_empty() {
                req = req.header("Authorization", &tok);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("openlist upload: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;

            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    if status.as_u16() == 401 {
                        self.invalidate_cached_token(&tok);
                        if attempt == 0 && self.can_relogin() {
                            self.refresh_login_token(&tok).await?;
                            continue;
                        }
                    }
                    if !status.is_success() {
                        return Err(map_openlist_code(
                            "/api/fs/put",
                            &format!("HTTP {status}"),
                            status.as_u16() as i64,
                        ));
                    }
                    return Err(HexError::Parse(format!(
                        "openlist upload non-JSON response ({status}): {e}"
                    )));
                }
            };

            let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(500);
            if (code == 401 || status.as_u16() == 401) && attempt == 0 && self.can_relogin() {
                self.invalidate_cached_token(&tok);
                self.refresh_login_token(&tok).await?;
                continue;
            }
            if code != 200 {
                let msg = parsed
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("openlist upload failed");
                return Err(map_openlist_code("/api/fs/put", msg, code));
            }

            self.cache.clear();
            return Ok(UploadOutcome {
                rapid: false,
                file_name: clean,
                file_size: size as i64,
                sha1: String::new(),
                remote_dir_id: normalize_cloud_path(remote_dir_id),
                pick_code: Some(rel),
            });
        }
        Err(HexError::Auth(
            "openlist upload relogin retry exhausted".into(),
        ))
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        Ok(SpaceInfo::default())
    }
}

/// Public helper exposing per-segment URL path encoding (preserves `/`, encodes spaces as `%20`).
pub fn encode_openlist_file_path(path: &str) -> String {
    escape_url_path_segments(path)
}

fn parse_openlist_item(item: &Value, parent_rel: &str, entry_rel: &str) -> VfsFile {
    let raw_name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let name = if raw_name.is_empty() {
        basename_cloud_path(entry_rel)
    } else {
        raw_name.to_owned()
    };
    let is_dir = item.get("is_dir").and_then(Value::as_bool).unwrap_or(false);
    let size = item.get("size").and_then(Value::as_i64).unwrap_or(0);
    let sha1 = item
        .pointer("/hash_info/sha1")
        .or_else(|| item.pointer("/hash_info/md5"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let thumb_url = item
        .get("thumb")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let modified = item.get("modified").and_then(Value::as_str).unwrap_or("");
    let created = item.get("created").and_then(Value::as_str).unwrap_or("");
    VfsFile {
        id: entry_rel.to_owned(),
        parent_id: parent_rel.to_owned(),
        name,
        path: entry_rel.to_owned(),
        size: if is_dir { 0 } else { size },
        is_dir,
        pick_code: entry_rel.to_owned(),
        sha1,
        thumb_url,
        modified_at: parse_flexible_datetime(modified).or_else(|| parse_flexible_datetime(created)),
    }
}

fn map_openlist_code(endpoint: &str, message: &str, code: i64) -> HexError {
    match code {
        400 => HexError::InvalidInput(format!("openlist [{endpoint}]: {message} ({code})")),
        401 | 403 => HexError::Auth(format!("openlist [{endpoint}]: {message} ({code})")),
        404 => HexError::NotFound(format!("openlist [{endpoint}]: {message} ({code})")),
        429 => HexError::RateLimited(format!("openlist [{endpoint}]: {message} ({code})")),
        _ => HexError::Upstream {
            code,
            message: format!("openlist [{endpoint}]: {message}"),
        },
    }
}

fn parent_cloud_path(clean: &str) -> String {
    let norm = normalize_cloud_path(clean);
    if norm == "/" {
        return "/".to_owned();
    }
    match norm.rsplit_once('/') {
        Some(("", _)) | None => "/".to_owned(),
        Some((p, _)) => p.to_owned(),
    }
}

fn basename_cloud_path(clean: &str) -> String {
    let norm = normalize_cloud_path(clean);
    if norm == "/" {
        return "/".to_owned();
    }
    norm.rsplit('/').next().unwrap_or("/").to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::util::mock_http::{MockResponse, MockServer};

    #[test]
    fn encodes_file_path_per_segment_preserving_slashes_and_percent20_spaces() {
        assert_eq!(
            encode_openlist_file_path("/Movies/My Film (2024)/Demo 1.mkv"),
            "/Movies/My%20Film%20%282024%29/Demo%201.mkv"
        );
        assert_eq!(encode_openlist_file_path("/"), "/");
    }

    #[tokio::test]
    async fn handles_401_relogin_json_code_check_d_fallback_headers_and_streaming_upload() {
        let login_calls = Arc::new(AtomicUsize::new(0));
        let seen_file_path = Arc::new(std::sync::Mutex::new(String::new()));
        let seen_upload = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let lc = login_calls.clone();
        let sfp = seen_file_path.clone();
        let su = seen_upload.clone();

        let server = MockServer::start(move |req| match req.path.as_str() {
            "/api/auth/login" => {
                let n = lc.fetch_add(1, Ordering::SeqCst);
                let tok = if n == 0 { "tok-v1" } else { "tok-v2" };
                MockResponse::json(200, json!({ "code": 200, "data": { "token": tok } }))
            }
            "/api/fs/get" => {
                // First request with tok-v1 gets JSON code 401 (with HTTP 200!) -> triggers relogin
                if req.headers.get("authorization").map(String::as_str) == Some("tok-v1") {
                    return MockResponse::json(
                        200,
                        json!({ "code": 401, "message": "token expired" }),
                    );
                }
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let path = body.get("path").and_then(Value::as_str).unwrap_or("");
                if path == "/media/NoRaw.mkv" {
                    // Empty raw_url -> must fallback to {base}/d/media/NoRaw.mkv?sign=sig123
                    return MockResponse::json(
                        200,
                        json!({
                            "code": 200,
                            "data": {
                                "name": "NoRaw.mkv",
                                "size": 2048,
                                "is_dir": false,
                                "raw_url": "",
                                "sign": "sig123",
                                "header": ""
                            }
                        }),
                    );
                }
                if path == "/media/RelRaw.mkv" {
                    return MockResponse::json(
                        200,
                        json!({
                            "code": 200,
                            "data": {
                                "name": "RelRaw.mkv",
                                "size": 4096,
                                "is_dir": false,
                                "raw_url": "/p/rel.mkv",
                                "header": { "Referer": "https://ref.example" }
                            }
                        }),
                    );
                }
                MockResponse::json(
                    200,
                    json!({
                        "code": 200,
                        "data": { "name": "Movies", "size": 0, "is_dir": true }
                    }),
                )
            }
            "/api/fs/put" => {
                if let Some(fp) = req.headers.get("file-path") {
                    *sfp.lock().unwrap() = fp.clone();
                }
                su.lock().unwrap().extend_from_slice(&req.body);
                // HTTP 200 with JSON code 500 should fail if header path has "fail"
                if req
                    .headers
                    .get("file-path")
                    .is_some_and(|p| p.contains("fail"))
                {
                    return MockResponse::json(200, json!({ "code": 500, "message": "disk full" }));
                }
                MockResponse::json(200, json!({ "code": 200, "message": "success" }))
            }
            "/api/fs/copy" => MockResponse::json(200, json!({ "code": 200, "message": "success" })),
            "/api/fs/search" => MockResponse::json(
                200,
                json!({
                    "code": 200,
                    "data": {
                        "total": 1,
                        "content": [{
                            "parent": "/media/Movies",
                            "name": "Found.mkv",
                            "is_dir": false,
                            "size": 100
                        }]
                    }
                }),
            ),
            _ => MockResponse::json(200, json!({ "code": 404, "message": "not found" })),
        })
        .await;

        let drv = OpenListDriver::new_with_config(OpenListConfig {
            name: "ol".into(),
            base_url: server.base_url.clone(),
            root_path: "/media".into(),
            username: "admin".into(),
            password: "secret".into(),
            ..Default::default()
        });

        // 1. Real get_dir_by_path hits /api/fs/get; first tok-v1 gets JSON 401 -> relogin to tok-v2
        let dir = drv.get_dir_by_path("/Movies").await.unwrap();
        assert!(dir.is_dir);
        assert_eq!(dir.name, "Movies");
        assert_eq!(login_calls.load(Ordering::SeqCst), 2);

        // 2. resolve_download /d fallback when raw_url is empty (and string header "" ignored)
        // Must NOT stuff bare User-Agent so clean 302 links stay direct!
        let dl1 = drv.resolve_download("/NoRaw.mkv", "TestUA").await.unwrap();
        assert_eq!(
            dl1.url,
            format!("{}/d/media/NoRaw.mkv?sign=sig123", server.base_url)
        );
        assert_eq!(dl1.file_size, 2048);
        assert!(dl1.headers.is_empty());
        assert!(!dl1.requires_proxy_headers());
        assert!(!dl1.requires_proxy_for_client_ua("TestUA"));
        assert!(!dl1.requires_proxy_for_client_ua("OtherPlayer/1.0"));

        // 3. resolve_download resolves relative raw_url and passes through genuine upstream data.header
        let dl2 = drv.resolve_download("/RelRaw.mkv", "TestUA").await.unwrap();
        assert_eq!(dl2.url, format!("{}/p/rel.mkv", server.base_url));
        assert_eq!(
            dl2.headers.get("Referer").map(String::as_str),
            Some("https://ref.example")
        );
        assert!(!dl2.headers.contains_key("User-Agent"));
        assert!(dl2.requires_proxy_headers());

        // 4. Streaming upload encodes File-Path per segment (preserving `/`) and checks JSON code
        let tmp = tempfile::tempdir().unwrap();
        let fpath = tmp.path().join("space file.mkv");
        let payload = b"openlist-streaming-payload-bytes";
        tokio::fs::write(&fpath, payload).await.unwrap();
        let out = drv
            .upload_file(&fpath, "/Movies", "space file.mkv")
            .await
            .unwrap();
        assert_eq!(out.file_size, payload.len() as i64);
        assert_eq!(
            *seen_file_path.lock().unwrap(),
            "/media/Movies/space%20file.mkv"
        );
        assert_eq!(seen_upload.lock().unwrap().as_slice(), payload);

        // HTTP 200 + JSON code 500 must return Err!
        assert!(
            drv.upload_file(&fpath, "/Movies", "fail.mkv")
                .await
                .is_err()
        );

        // 5. Copy & Search strip root_path cleanly
        drv.copy_files("/Dest", &["/Movies/a.mkv".into()])
            .await
            .unwrap();
        let hits = drv.search_files("Found", "/").await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/Movies/Found.mkv");
    }

    #[test]
    fn openlist_config_from_plugin_instance_exposes_insecure_tls() {
        let inst = PluginInstanceConfig {
            id: "ol-selfsigned".into(),
            name: "SelfSigned".into(),
            base_url: "https://192.168.1.5:5244".into(),
            insecure_tls: true,
            ..Default::default()
        };
        let cfg = OpenListConfig::from_plugin_instance(&inst);
        assert!(cfg.insecure_tls);
        let drv = OpenListDriver::new_with_config(cfg);
        assert!(drv.insecure_tls());
    }
}
