use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::Utc;
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, RequestPriority, Result, SpaceInfo, StorageDriver,
    UploadOutcome, VfsFile, VfsKind, normalize_cloud_path,
};
use hexgate_p115::{Driver115, Open115Client};

/// Routing strategy for `DualDriver115` when both Cookie (`Driver115`) and Open115 (`Open115Client`)
/// are configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dual115RoutingPolicy {
    /// Route read/list/search/download/space operations to Open115 first (preserving Cookie quota),
    /// with automatic fallback to Cookie on recoverable errors. Write/tree/share/offline/upload
    /// route to Cookie first.
    #[default]
    PreferOpenForReads,
    /// Route to Cookie first; fall back to Open115 on recoverable errors for Open115-supported ops.
    PreferCookie,
    /// Route all Open115-supported read & write ops to Open115 first, with Cookie fallback.
    OpenFirstAll,
    /// Route all `StorageDriver` calls exclusively to Cookie (Open115 only used for cloud M3U8 HLS).
    CookieOnly,
}

#[derive(Debug, Clone)]
pub struct Dual115Config {
    pub policy: Dual115RoutingPolicy,
    pub allow_fallback: bool,
    /// Optional daily API call cap for Open115 before spilling over to Cookie automatically.
    pub open_daily_budget: Option<u64>,
}

impl Default for Dual115Config {
    fn default() -> Self {
        Self {
            policy: Dual115RoutingPolicy::PreferOpenForReads,
            allow_fallback: true,
            open_daily_budget: None,
        }
    }
}

struct OpenDailyQuotaTracker {
    day_ordinal: AtomicU64,
    used: AtomicU64,
    limit: Option<u64>,
}

impl OpenDailyQuotaTracker {
    fn new(limit: Option<u64>) -> Self {
        Self {
            day_ordinal: AtomicU64::new(current_utc_day()),
            used: AtomicU64::new(0),
            limit,
        }
    }

    fn try_consume(&self) -> bool {
        let today = current_utc_day();
        let prev = self.day_ordinal.load(Ordering::Relaxed);
        if prev != today
            && self
                .day_ordinal
                .compare_exchange(prev, today, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        {
            self.used.store(0, Ordering::SeqCst);
        }
        let Some(cap) = self.limit else {
            self.used.fetch_add(1, Ordering::Relaxed);
            return true;
        };
        let prev_used = self.used.fetch_add(1, Ordering::SeqCst);
        if prev_used < cap {
            true
        } else {
            self.used.fetch_sub(1, Ordering::SeqCst);
            false
        }
    }

    fn used_today(&self) -> u64 {
        if self.day_ordinal.load(Ordering::Relaxed) != current_utc_day() {
            0
        } else {
            self.used.load(Ordering::Relaxed)
        }
    }
}

fn current_utc_day() -> u64 {
    (Utc::now().timestamp() / 86_400).max(0) as u64
}

/// Reports whether an upstream error (rate limit, cooldown, daily budget, WAF/risk block,
/// HTTP 405/429, auth expiration, cancellation, or timeout) MUST immediately abort dual-driver
/// fallback to prevent amplifying risk-control pressure.
/// 1:1 port of Go `internal/vfs/types.go:ShouldAbortFallback`.
pub fn should_abort_fallback(err: &HexError) -> bool {
    if matches!(
        err,
        HexError::RateLimited(_)
            | HexError::RiskBlocked(_)
            | HexError::Auth(_)
            | HexError::DailyBudgetExceeded { .. }
            | HexError::RateLimitCooldown { .. }
            | HexError::Upstream {
                code: 401 | 99 | 405 | 429 | 911,
                ..
            }
    ) {
        return true;
    }
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    msg.contains("限流")
        || msg.contains("冷却")
        || msg.contains("风控")
        || msg.contains("访问被阻断")
        || msg.contains("安全威胁")
        || msg.contains("未登录")
        || msg.contains("日配额")
        || msg.contains("每日预算")
        || lower.contains("rate limit")
        || lower.contains("rate_limited")
        || lower.contains("too many requests")
        || lower.contains("cooldown")
        || lower.contains("daily budget")
        || lower.contains("risk_blocked")
        || lower.contains("risk blocked")
        || lower.contains("http 405")
        || lower.contains("status 405")
        || lower.contains("405 not allowed")
        || lower.contains("http 429")
        || lower.contains("status 429")
        || lower.contains("429 too many")
        || lower.contains("canceled")
        || lower.contains("cancelled")
        || lower.contains("timed out")
        || lower.contains("timeout")
}

/// Sort batch rename entries deepest-path-first so renaming a parent directory never invalidates
/// child paths before children are renamed (1:1 port of Go `dualdriver.go:BatchRename`).
pub fn sort_rename_keys_deepest_first(renames: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = renames
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    entries.sort_by(|(a, _), (b, _)| {
        let da = a.matches('/').count();
        let db = b.matches('/').count();
        db.cmp(&da)
            .then_with(|| b.len().cmp(&a.len()))
            .then_with(|| a.cmp(b))
    });
    entries
}

/// Execute a dual-backend operation trying `primary` first, and falling back to `secondary` ONLY
/// when `allow_fallback` is true AND `!should_abort_fallback(&err)`.
async fn route_dual_op<T, FP, FutP, FS, FutS>(
    primary: FP,
    secondary: FS,
    allow_fallback: bool,
) -> Result<(T, bool)>
where
    FP: FnOnce() -> FutP,
    FutP: Future<Output = Result<T>>,
    FS: FnOnce() -> FutS,
    FutS: Future<Output = Result<T>>,
{
    match primary().await {
        Ok(val) => Ok((val, false)),
        Err(err) => {
            if !allow_fallback || should_abort_fallback(&err) {
                return Err(err);
            }
            tracing::warn!(error = %err, "DualDriver115 primary failed recoverably; falling back to secondary");
            secondary().await.map(|v| (v, true))
        }
    }
}

/// Dual-mode 115 driver combining Cookie `Driver115` (high-throughput flat scan, rapid upload,
/// behavior incremental sync, shares, offline downloads) with optional 115 Open Platform client
/// (OAuth2 reads/downloads/writes + cloud M3U8), with policy-based read/write routing, quota cap,
/// smart fallback, and risk-control abort guard.
pub struct DualDriver115 {
    cookie_driver: Arc<Driver115>,
    open_client: Option<Arc<Open115Client>>,
    config: Dual115Config,
    open_quota: OpenDailyQuotaTracker,
    last_download_driver: RwLock<String>,
}

impl DualDriver115 {
    /// Backward-compatible constructor. Defaults to `PreferOpenForReads` with fallback enabled
    /// whenever `open_client` is `Some`.
    pub fn new(cookie_driver: Arc<Driver115>, open_client: Option<Arc<Open115Client>>) -> Self {
        Self::new_with_config(cookie_driver, open_client, Dual115Config::default())
    }

    pub fn new_with_config(
        cookie_driver: Arc<Driver115>,
        open_client: Option<Arc<Open115Client>>,
        config: Dual115Config,
    ) -> Self {
        let open_quota = OpenDailyQuotaTracker::new(config.open_daily_budget);
        Self {
            cookie_driver,
            open_client,
            config,
            open_quota,
            last_download_driver: RwLock::new("115".to_owned()),
        }
    }

    pub fn with_policy(mut self, policy: Dual115RoutingPolicy) -> Self {
        self.config.policy = policy;
        self
    }

    pub fn with_allow_fallback(mut self, allow: bool) -> Self {
        self.config.allow_fallback = allow;
        self
    }

    pub fn with_open_daily_budget(mut self, limit: Option<u64>) -> Self {
        self.config.open_daily_budget = limit;
        self.open_quota = OpenDailyQuotaTracker::new(limit);
        self
    }

    pub fn open_client(&self) -> Option<&Arc<Open115Client>> {
        self.open_client.as_ref()
    }

    pub fn cookie_driver(&self) -> &Arc<Driver115> {
        &self.cookie_driver
    }

    pub fn has_cookie(&self) -> bool {
        true
    }

    /// Returns the attached `Open115Client` ONLY when it explicitly matches the primary Cookie
    /// `Driver115`'s numeric UID (fail-closed: returns `None` when either UID is missing or
    /// mismatched, preventing cross-UID reads, writes, fallbacks, or HLS calls).
    pub fn matched_open_client(&self) -> Option<&Arc<Open115Client>> {
        let open = self.open_client.as_ref()?;
        if open.matches_cookie_driver(&self.cookie_driver) {
            Some(open)
        } else {
            None
        }
    }

    /// Reports whether the attached Open115 client is UID-matched to the Cookie driver.
    pub fn is_open_uid_matched(&self) -> bool {
        self.matched_open_client().is_some()
    }

    pub fn policy(&self) -> Dual115RoutingPolicy {
        self.config.policy
    }

    pub fn has_open(&self) -> bool {
        self.is_open_uid_matched()
    }

    pub fn open_calls_today(&self) -> u64 {
        self.open_quota.used_today()
    }

    pub fn last_download_driver_type(&self) -> String {
        self.last_download_driver
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "115".to_owned())
    }

    fn set_last_download_driver(&self, kind: &str) {
        if let Ok(mut w) = self.last_download_driver.write() {
            *w = kind.to_owned();
        }
    }

    fn prefer_open_for_read(&self) -> Option<&Arc<Open115Client>> {
        if matches!(
            self.config.policy,
            Dual115RoutingPolicy::PreferOpenForReads | Dual115RoutingPolicy::OpenFirstAll
        ) && let Some(open) = self.matched_open_client()
            && self.open_quota.try_consume()
        {
            return Some(open);
        }
        None
    }

    fn prefer_open_for_write(&self) -> Option<&Arc<Open115Client>> {
        if self.config.policy == Dual115RoutingPolicy::OpenFirstAll
            && let Some(open) = self.matched_open_client()
            && self.open_quota.try_consume()
        {
            return Some(open);
        }
        None
    }

    fn fallback_open(&self) -> Option<&Arc<Open115Client>> {
        if self.config.allow_fallback
            && self.config.policy != Dual115RoutingPolicy::CookieOnly
            && let Some(open) = self.matched_open_client()
            && self.open_quota.try_consume()
        {
            return Some(open);
        }
        None
    }

    async fn list_dir_via_open(open: &Open115Client, dir_id: &str) -> Result<Vec<VfsFile>> {
        const PAGE_LIMIT: usize = 1150;
        let cid = if dir_id.trim().is_empty() || dir_id.trim() == "/" {
            "0"
        } else {
            dir_id.trim()
        };
        let mut out = Vec::new();
        let mut offset = 0usize;
        for _ in 0..200 {
            let page = open.list_files(cid, offset, PAGE_LIMIT).await?;
            let got = page.len();
            out.extend(page);
            if got < PAGE_LIMIT {
                break;
            }
            offset += got;
        }
        Ok(out)
    }

    async fn walk_dir_by_path_via_open(open: &Open115Client, path: &str) -> Result<VfsFile> {
        let norm = normalize_cloud_path(path);
        if norm == "/" {
            return Ok(VfsFile {
                id: "0".into(),
                name: "/".into(),
                path: "/".into(),
                is_dir: true,
                ..Default::default()
            });
        }
        let mut cur_id = "0".to_owned();
        let mut last = None;
        for seg in norm
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
        {
            let items = Self::list_dir_via_open(open, &cur_id).await?;
            let found = items
                .into_iter()
                .find(|e| e.is_dir && e.name == seg)
                .ok_or_else(|| {
                    HexError::NotFound(format!("115 open dir not found: {seg} in {norm}"))
                })?;
            cur_id = found.id.clone();
            last = Some(found);
        }
        let mut res =
            last.ok_or_else(|| HexError::NotFound(format!("115 open dir not found: {norm}")))?;
        res.path = norm;
        Ok(res)
    }

    /// Resolve cloud M3U8 transcode streams via 115 Open Platform when UID-matched (zero local FFmpeg!).
    pub async fn resolve_cloud_hls(&self, pick_code: &str) -> Result<Option<serde_json::Value>> {
        let Some(open) = self.matched_open_client() else {
            return Ok(None);
        };
        let info = open.video_play(pick_code).await?;
        Ok(Some(serde_json::to_value(info).unwrap_or_default()))
    }
}

#[async_trait]
impl StorageDriver for DualDriver115 {
    fn kind(&self) -> VfsKind {
        VfsKind::P115
    }

    fn account_name(&self) -> &str {
        self.cookie_driver.account_name()
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        self.get_dir_by_path_with_priority(path, RequestPriority::Foreground)
            .await
    }

    async fn get_dir_by_path_with_priority(
        &self,
        path: &str,
        priority: RequestPriority,
    ) -> Result<VfsFile> {
        if let Some(open) = self.prefer_open_for_write() {
            let (res, _) = route_dual_op(
                || Self::walk_dir_by_path_via_open(open, path),
                || {
                    self.cookie_driver
                        .get_dir_by_path_with_priority(path, priority)
                },
                self.config.allow_fallback,
            )
            .await?;
            return Ok(res);
        }

        // Cookie `files/getid` is O(1) single request; fallback to Open115 walk on recoverable failure.
        match self
            .cookie_driver
            .get_dir_by_path_with_priority(path, priority)
            .await
        {
            Ok(v) => Ok(v),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return Self::walk_dir_by_path_via_open(open, path).await;
                }
                Err(err)
            }
        }
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        if let Some(open) = self.prefer_open_for_read() {
            let (res, _) = route_dual_op(
                || Self::list_dir_via_open(open, dir_id),
                || self.cookie_driver.list_dir(dir_id),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(res);
        }
        match self.cookie_driver.list_dir(dir_id).await {
            Ok(v) => Ok(v),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return Self::list_dir_via_open(open, dir_id).await;
                }
                Err(err)
            }
        }
    }

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        if let Some(open) = self.prefer_open_for_read() {
            let (res, _) = route_dual_op(
                || async {
                    let items = open.search_files(name, parent_dir_id, 100).await?;
                    Ok(items
                        .into_iter()
                        .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)))
                },
                || self.cookie_driver.search_file_in_dir(parent_dir_id, name),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(res);
        }
        match self
            .cookie_driver
            .search_file_in_dir(parent_dir_id, name)
            .await
        {
            Ok(v) => Ok(v),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    let items = open.search_files(name, parent_dir_id, 100).await?;
                    return Ok(items
                        .into_iter()
                        .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)));
                }
                Err(err)
            }
        }
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        self.cookie_driver
            .list_flat_tree(dir_id, root_path, file_type)
            .await
    }

    async fn list_flat_tree_with_dirs(
        &self,
        dir_id: &str,
        root_path: &str,
        file_type: Option<u8>,
    ) -> Result<(Vec<VfsFile>, HashMap<String, String>)> {
        self.cookie_driver
            .list_flat_tree_with_dirs(dir_id, root_path, file_type)
            .await
    }

    async fn resolve_download(&self, pick_code: &str, user_agent: &str) -> Result<DownloadInfo> {
        self.resolve_download_with_priority(pick_code, user_agent, RequestPriority::Foreground)
            .await
    }

    async fn resolve_download_with_priority(
        &self,
        pick_code: &str,
        user_agent: &str,
        priority: RequestPriority,
    ) -> Result<DownloadInfo> {
        if let Some(open) = self.prefer_open_for_read() {
            let (info, fell_back) = route_dual_op(
                || open.download_url_with_priority(pick_code, user_agent, priority),
                || {
                    self.cookie_driver
                        .resolve_download_with_priority(pick_code, user_agent, priority)
                },
                self.config.allow_fallback,
            )
            .await?;
            self.set_last_download_driver(if fell_back { "115" } else { "115open" });
            return Ok(info);
        }

        match self
            .cookie_driver
            .resolve_download_with_priority(pick_code, user_agent, priority)
            .await
        {
            Ok(info) => {
                self.set_last_download_driver("115");
                Ok(info)
            }
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    let info = open
                        .download_url_with_priority(pick_code, user_agent, priority)
                        .await?;
                    self.set_last_download_driver("115open");
                    return Ok(info);
                }
                Err(err)
            }
        }
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        if let Some(open) = self.prefer_open_for_write() {
            let (id, _) = route_dual_op(
                || async { Ok(open.mkdir(parent_id, name).await?.id) },
                || self.cookie_driver.mkdir(parent_id, name),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(id);
        }
        match self.cookie_driver.mkdir(parent_id, name).await {
            Ok(id) => Ok(id),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return Ok(open.mkdir(parent_id, name).await?.id);
                }
                Err(err)
            }
        }
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if let Some(open) = self.prefer_open_for_write() {
            let ((), _) = route_dual_op(
                || open.move_files(dst_dir_id, file_ids),
                || self.cookie_driver.move_files(dst_dir_id, file_ids),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(());
        }
        match self.cookie_driver.move_files(dst_dir_id, file_ids).await {
            Ok(()) => Ok(()),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return open.move_files(dst_dir_id, file_ids).await;
                }
                Err(err)
            }
        }
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if let Some(open) = self.prefer_open_for_write() {
            let ((), _) = route_dual_op(
                || open.copy_files(dst_dir_id, file_ids),
                || self.cookie_driver.copy_files(dst_dir_id, file_ids),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(());
        }
        match self.cookie_driver.copy_files(dst_dir_id, file_ids).await {
            Ok(()) => Ok(()),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return open.copy_files(dst_dir_id, file_ids).await;
                }
                Err(err)
            }
        }
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        if renames.is_empty() {
            return Ok(());
        }
        let ordered = sort_rename_keys_deepest_first(renames);

        if let Some(open) = self.prefer_open_for_write() {
            let mut failed_idx = None;
            let mut open_err = None;
            for (idx, (id, new_name)) in ordered.iter().enumerate() {
                if let Err(err) = open.rename_file(id, new_name).await {
                    if !self.config.allow_fallback || should_abort_fallback(&err) {
                        return Err(err);
                    }
                    failed_idx = Some(idx);
                    open_err = Some(err);
                    break;
                }
            }
            if let Some(start) = failed_idx {
                let remaining: HashMap<String, String> = ordered[start..].iter().cloned().collect();
                tracing::warn!(
                    error = %open_err.unwrap(),
                    remaining = remaining.len(),
                    "DualDriver115 Open115 batch_rename failed recoverably; falling back to Cookie"
                );
                return self.cookie_driver.batch_rename(&remaining).await;
            }
            return Ok(());
        }

        // Default Cookie path: execute in deepest-first order when keys contain paths,
        // or batch directly when keys are flat 115 numeric file IDs.
        let has_path_keys = ordered.iter().any(|(k, _)| k.contains('/'));
        if has_path_keys {
            for (k, v) in &ordered {
                let single = HashMap::from([(k.clone(), v.clone())]);
                if let Err(err) = self.cookie_driver.batch_rename(&single).await {
                    if !self.config.allow_fallback || should_abort_fallback(&err) {
                        return Err(err);
                    }
                    if let Some(open) = self.fallback_open() {
                        open.rename_file(k, v).await?;
                    } else {
                        return Err(err);
                    }
                }
            }
            return Ok(());
        }

        match self.cookie_driver.batch_rename(renames).await {
            Ok(()) => Ok(()),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    for (id, new_name) in &ordered {
                        open.rename_file(id, new_name).await?;
                    }
                    return Ok(());
                }
                Err(err)
            }
        }
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        if let Some(open) = self.prefer_open_for_write() {
            let ((), _) = route_dual_op(
                || open.delete_files(file_ids),
                || self.cookie_driver.delete_files(file_ids),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(());
        }
        match self.cookie_driver.delete_files(file_ids).await {
            Ok(()) => Ok(()),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return open.delete_files(file_ids).await;
                }
                Err(err)
            }
        }
    }

    async fn list_share_files(
        &self,
        share_code: &str,
        receive_code: &str,
        cid: &str,
    ) -> Result<Vec<VfsFile>> {
        self.cookie_driver
            .list_share_files(share_code, receive_code, cid)
            .await
    }

    async fn receive_share(
        &self,
        share_code: &str,
        receive_code: &str,
        target_dir_id: &str,
    ) -> Result<()> {
        self.cookie_driver
            .receive_share(share_code, receive_code, target_dir_id)
            .await
    }

    async fn receive_share_selective(
        &self,
        share_code: &str,
        receive_code: &str,
        target_dir_id: &str,
        file_ids: Option<&[String]>,
    ) -> Result<()> {
        self.cookie_driver
            .receive_share_selective(share_code, receive_code, target_dir_id, file_ids)
            .await
    }

    async fn add_offline_download(&self, url: &str, target_dir_id: &str) -> Result<String> {
        self.cookie_driver
            .add_offline_download(url, target_dir_id)
            .await
    }

    async fn add_offline_downloads(
        &self,
        urls: &[String],
        target_dir_id: &str,
    ) -> Result<Vec<String>> {
        self.cookie_driver
            .add_offline_downloads(urls, target_dir_id)
            .await
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        self.cookie_driver
            .upload_file(local_path, remote_dir_id, remote_name)
            .await
    }

    async fn upload_file_with_sha1(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
        sha1: Option<&str>,
    ) -> Result<UploadOutcome> {
        self.cookie_driver
            .upload_file_with_sha1(local_path, remote_dir_id, remote_name, sha1)
            .await
    }

    async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
        self.cookie_driver.list_changes(offset, limit).await
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        if let Some(open) = self.prefer_open_for_read() {
            let (res, _) = route_dual_op(
                || async { Ok(open.user_info().await?.space) },
                || self.cookie_driver.space_info(),
                self.config.allow_fallback,
            )
            .await?;
            return Ok(res);
        }
        match self.cookie_driver.space_info().await {
            Ok(sp) => Ok(sp),
            Err(err) => {
                if !self.config.allow_fallback || should_abort_fallback(&err) {
                    return Err(err);
                }
                if let Some(open) = self.fallback_open() {
                    return Ok(open.user_info().await?.space);
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::json;

    use super::*;
    use crate::util::mock_http::{MockResponse, MockServer};

    #[test]
    fn abort_fallback_triggers_on_risk_405_waf_auth_rate_limit_budget_and_cooldown() {
        assert!(should_abort_fallback(&HexError::RateLimited("429".into())));
        assert!(should_abort_fallback(&HexError::RiskBlocked(
            "WAF block".into()
        )));
        assert!(should_abort_fallback(&HexError::Auth("expired".into())));
        assert!(should_abort_fallback(&HexError::DailyBudgetExceeded {
            account: "a".into(),
            used: 100,
            limit: 100,
        }));
        assert!(should_abort_fallback(&HexError::RateLimitCooldown {
            account: "a".into(),
            until: "later".into(),
        }));
        assert!(should_abort_fallback(&HexError::Upstream {
            code: 405,
            message: "not allowed".into(),
        }));
        assert!(should_abort_fallback(&HexError::Other(
            "上游返回 HTTP 405 Not Allowed".into()
        )));
        assert!(should_abort_fallback(&HexError::Other(
            "触发风控：访问被阻断".into()
        )));

        // Recoverable errors MUST NOT abort fallback
        assert!(!should_abort_fallback(&HexError::NotFound(
            "empty downurl".into()
        )));
        assert!(!should_abort_fallback(&HexError::Unsupported(
            "not supported".into()
        )));
        assert!(!should_abort_fallback(&HexError::Upstream {
            code: 500,
            message: "temporary internal error".into(),
        }));
    }

    #[test]
    fn sort_rename_keys_deepest_first_renames_children_before_parents() {
        let mut m = HashMap::new();
        m.insert("/Media".into(), "Media2".into());
        m.insert("/Media/Show/Season 1".into(), "S01".into());
        m.insert("/Media/Show".into(), "Show2".into());
        m.insert("/Media/Show/Season 1/E01.mkv".into(), "ep1.mkv".into());
        m.insert("/Media/Alpha".into(), "Alpha2".into());

        let ordered = sort_rename_keys_deepest_first(&m);
        let keys: Vec<&str> = ordered.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "/Media/Show/Season 1/E01.mkv",
                "/Media/Show/Season 1",
                "/Media/Alpha",
                "/Media/Show",
                "/Media",
            ]
        );
    }

    #[tokio::test]
    async fn route_dual_op_falls_back_on_recoverable_and_aborts_on_risk() {
        // Recoverable -> calls secondary
        let sec_called = Arc::new(AtomicBool::new(false));
        let sc = sec_called.clone();
        let (val, fell_back) = route_dual_op(
            || async { Err::<&str, _>(HexError::NotFound("transient miss".into())) },
            || async move {
                sc.store(true, Ordering::SeqCst);
                Ok("from-secondary")
            },
            true,
        )
        .await
        .unwrap();
        assert_eq!(val, "from-secondary");
        assert!(fell_back);
        assert!(sec_called.load(Ordering::SeqCst));

        // Risk / 405 -> aborts immediately without calling secondary!
        let sec_called2 = Arc::new(AtomicBool::new(false));
        let sc2 = sec_called2.clone();
        let res = route_dual_op(
            || async { Err::<&str, _>(HexError::RiskBlocked("405 WAF".into())) },
            || async move {
                sc2.store(true, Ordering::SeqCst);
                Ok("must-not-run")
            },
            true,
        )
        .await;
        assert!(matches!(res, Err(HexError::RiskBlocked(_))));
        assert!(!sec_called2.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn open_daily_quota_and_real_open115_read_routing() {
        let server = MockServer::start(|req| {
            let p = req.path.split('?').next().unwrap_or(&req.path);
            match p {
                "/open/ufile/files" => MockResponse::json(
                    200,
                    json!({
                        "state": true,
                        "code": 0,
                        "data": [{
                            "fid": "101",
                            "pid": "0",
                            "fn": "FromOpen.mkv",
                            "fs": 4096,
                            "fc": "1",
                            "pc": "pc101"
                        }]
                    }),
                ),
                "/open/ufile/downurl" => MockResponse::json(
                    200,
                    json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "101": {
                                "file_name": "FromOpen.mkv",
                                "file_size": 4096,
                                "url": { "url": "https://cdn.115.com/open/FromOpen.mkv" }
                            }
                        }
                    }),
                ),
                "/open/user/info" => MockResponse::json(
                    200,
                    json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "user_id": "1",
                            "user_name": "open_user",
                            "rt_space_info": {
                                "all_total": { "size": 10000 },
                                "all_use": { "size": 2500 },
                                "all_remain": { "size": 7500 }
                            }
                        }
                    }),
                ),
                _ => MockResponse::json(404, json!({ "state": false, "code": 404 })),
            }
        })
        .await;

        let cookie_drv = Arc::new(
            Driver115::new(
                "main",
                "UID=1_A1_1; CID=test; SEID=test",
                None,
                hexgate_core::AccountBudgetRegistry::default(),
                5.0,
                5.0,
                0,
            )
            .unwrap(),
        );
        let open_cli = Arc::new(
            Open115Client::new("open-tok", "open-rt")
                .unwrap()
                .with_user_id("1")
                .with_base_urls(&server.base_url, &server.base_url, &server.base_url),
        );

        let dual = DualDriver115::new_with_config(
            cookie_drv,
            Some(open_cli),
            Dual115Config {
                policy: Dual115RoutingPolicy::PreferOpenForReads,
                allow_fallback: false,
                open_daily_budget: Some(3),
            },
        );

        assert!(dual.is_open_uid_matched());
        assert!(dual.has_open());

        let entries = dual.list_dir("0").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "FromOpen.mkv");

        let dl = dual.resolve_download("pc101", "UA").await.unwrap();
        assert_eq!(dl.url, "https://cdn.115.com/open/FromOpen.mkv");
        assert_eq!(dual.last_download_driver_type(), "115open");

        let sp = dual.space_info().await.unwrap();
        assert_eq!(sp.total_bytes, 10_000);
        assert_eq!(sp.used_bytes, 2_500);
        assert_eq!(dual.open_calls_today(), 3);

        // 4th call exceeds open_daily_budget=3 -> quota returns false (spills over to Cookie)
        assert!(dual.prefer_open_for_read().is_none());
    }

    #[tokio::test]
    async fn cross_uid_and_unknown_uid_fail_closed_even_under_prefer_open() {
        let open_hits = Arc::new(AtomicU64::new(0));
        let hits_clone = open_hits.clone();
        let server = MockServer::start(move |_req| {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(200, json!({ "state": true, "code": 0, "data": [] }))
        })
        .await;

        let cookie_drv = Arc::new(
            Driver115::new(
                "main",
                "UID=12345_A1_1; CID=test; SEID=test",
                None,
                hexgate_core::AccountBudgetRegistry::default(),
                5.0,
                5.0,
                0,
            )
            .unwrap(),
        );

        // 1. Mismatched Open115 UID (99999 != 12345) under PreferOpenForReads + allow_fallback=true
        let mismatched_open = Arc::new(
            Open115Client::new("open-tok", "open-rt")
                .unwrap()
                .with_user_id("99999")
                .with_base_urls(&server.base_url, &server.base_url, &server.base_url),
        );
        let dual_mismatch = DualDriver115::new_with_config(
            cookie_drv.clone(),
            Some(mismatched_open),
            Dual115Config {
                policy: Dual115RoutingPolicy::PreferOpenForReads,
                allow_fallback: true,
                open_daily_budget: None,
            },
        );
        assert!(!dual_mismatch.is_open_uid_matched());
        assert!(!dual_mismatch.has_open());
        assert!(dual_mismatch.matched_open_client().is_none());
        assert!(dual_mismatch.prefer_open_for_read().is_none());
        assert!(dual_mismatch.prefer_open_for_write().is_none());
        assert!(dual_mismatch.fallback_open().is_none());
        assert!(
            dual_mismatch
                .resolve_cloud_hls("pc101")
                .await
                .unwrap()
                .is_none()
        );

        // Even OpenFirstAll refuses cross-UID open routing
        let dual_open_all = DualDriver115::new_with_config(
            cookie_drv.clone(),
            dual_mismatch.open_client().cloned(),
            Dual115Config {
                policy: Dual115RoutingPolicy::OpenFirstAll,
                allow_fallback: true,
                open_daily_budget: None,
            },
        );
        assert!(dual_open_all.prefer_open_for_read().is_none());
        assert!(dual_open_all.prefer_open_for_write().is_none());
        assert!(dual_open_all.fallback_open().is_none());

        // 2. Unknown Open115 UID (no with_user_id set) MUST ALSO fail closed
        let unknown_uid_open = Arc::new(
            Open115Client::new("open-tok", "open-rt")
                .unwrap()
                .with_base_urls(&server.base_url, &server.base_url, &server.base_url),
        );
        let dual_unknown = DualDriver115::new_with_config(
            cookie_drv.clone(),
            Some(unknown_uid_open),
            Dual115Config {
                policy: Dual115RoutingPolicy::PreferOpenForReads,
                allow_fallback: true,
                open_daily_budget: None,
            },
        );
        assert!(!dual_unknown.is_open_uid_matched());
        assert!(dual_unknown.prefer_open_for_read().is_none());
        assert!(dual_unknown.fallback_open().is_none());
        assert!(
            dual_unknown
                .resolve_cloud_hls("pc101")
                .await
                .unwrap()
                .is_none()
        );

        // 3. Matching UID under CookieOnly refuses open read/write/fallback routing
        let matched_open = Arc::new(
            Open115Client::new("open-tok", "open-rt")
                .unwrap()
                .with_user_id("12345")
                .with_base_urls(&server.base_url, &server.base_url, &server.base_url),
        );
        let dual_cookie_only = DualDriver115::new_with_config(
            cookie_drv,
            Some(matched_open),
            Dual115Config {
                policy: Dual115RoutingPolicy::CookieOnly,
                allow_fallback: true,
                open_daily_budget: None,
            },
        );
        assert!(dual_cookie_only.is_open_uid_matched());
        assert!(dual_cookie_only.prefer_open_for_read().is_none());
        assert!(dual_cookie_only.prefer_open_for_write().is_none());
        assert!(dual_cookie_only.fallback_open().is_none());

        // Zero requests ever hit the mock Open115 server across all fail-closed / CookieOnly cases
        assert_eq!(open_hits.load(Ordering::SeqCst), 0);
    }
}
