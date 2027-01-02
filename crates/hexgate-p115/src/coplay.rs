use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use hexgate_core::budget::RequestPriority;
use hexgate_core::vfs::{StorageDriver, VfsFile};
use hexgate_core::{HexError, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::driver::Driver115;

pub const DEFAULT_COPLAY_COPY_DIR: &str = "同播复制缓存";
pub const COPLAY_COPY_TTL: Duration = Duration::from_secs(24 * 3600);
pub const COPLAY_RETRY_CLEANUP_TTL: Duration = Duration::from_secs(3600);
pub const COPLAY_DELETE_BATCH_SIZE: usize = 50;

/// Minimal file operations required by the CoPlay concurrent-IP clone manager.
/// Implemented for `Driver115` in production and mockable in tests.
#[async_trait]
pub trait CoPlayFileOperator: Send + Sync {
    fn account_name(&self) -> &str;
    async fn list_files(&self, dir_id: &str) -> Result<Vec<VfsFile>>;
    async fn get_file_by_path(&self, path: &str) -> Result<VfsFile>;
    async fn make_dir(&self, parent_id: &str, dir_name: &str) -> Result<VfsFile>;
    async fn copy(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()>;
    async fn rename(&self, file_id: &str, new_name: &str) -> Result<()>;
    async fn delete(&self, file_ids: &[String]) -> Result<()>;
}

#[async_trait]
impl CoPlayFileOperator for Driver115 {
    fn account_name(&self) -> &str {
        StorageDriver::account_name(self)
    }

    async fn list_files(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        StorageDriver::list_dir(self, dir_id).await
    }

    async fn get_file_by_path(&self, path: &str) -> Result<VfsFile> {
        self.get_file_by_path_with_priority(path, RequestPriority::Foreground)
            .await
    }

    async fn make_dir(&self, parent_id: &str, dir_name: &str) -> Result<VfsFile> {
        let id = StorageDriver::mkdir(self, parent_id, dir_name).await?;
        Ok(VfsFile {
            id,
            parent_id: parent_id.to_owned(),
            name: dir_name.to_owned(),
            is_dir: true,
            ..Default::default()
        })
    }

    async fn copy(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        StorageDriver::copy_files(self, dst_dir_id, file_ids).await
    }

    async fn rename(&self, file_id: &str, new_name: &str) -> Result<()> {
        let mut map = HashMap::with_capacity(1);
        map.insert(file_id.to_owned(), new_name.to_owned());
        StorageDriver::batch_rename(self, &map).await
    }

    async fn delete(&self, file_ids: &[String]) -> Result<()> {
        StorageDriver::delete_files(self, file_ids).await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoPlaySession {
    pub path: String,
    pub client_ip: String,
    pub entry_name: String,
    pub slot: usize,
    pub clone_path: String,
    pub pick_code: String,
    pub file_name: String,
    #[serde(skip, default = "Instant::now")]
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
pub struct CoPlayCopyExpiry {
    pub entry_name: String,
    pub file_id: String,
    pub path: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoPlayStats {
    pub active_sessions: usize,
    pub scheduled_cleanups: usize,
    pub cached_dirs: usize,
}

enum SessionEntry {
    Ready(CoPlaySession),
    Initializing {
        path: String,
        entry_name: String,
        slot: usize,
        expires_at: Instant,
        notify: Arc<Notify>,
        result: Arc<Mutex<Option<std::result::Result<CoPlaySession, String>>>>,
    },
}

impl SessionEntry {
    fn path(&self) -> &str {
        match self {
            Self::Ready(s) => &s.path,
            Self::Initializing { path, .. } => path,
        }
    }

    fn entry_name(&self) -> &str {
        match self {
            Self::Ready(s) => &s.entry_name,
            Self::Initializing { entry_name, .. } => entry_name,
        }
    }

    fn slot(&self) -> usize {
        match self {
            Self::Ready(s) => s.slot,
            Self::Initializing { slot, .. } => *slot,
        }
    }

    fn expires_at(&self) -> Instant {
        match self {
            Self::Ready(s) => s.expires_at,
            Self::Initializing { expires_at, .. } => *expires_at,
        }
    }
}

/// Slot-based CoPlay concurrent-IP clone manager (1:1 port of Go `drivers/115/coplay.go`).
///
/// When multiple client IPs stream the same 115 file concurrently on the same account,
/// slot 0 streams the original file while slot `k >= 1` creates/reuses an isolated clone
/// `"{base} 复制{slot}{ext}"` under `同播复制缓存/<parent_dir>/` with a 24h cleanup TTL.
#[derive(Clone)]
pub struct CoPlayManager {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    copies: Arc<Mutex<HashMap<String, CoPlayCopyExpiry>>>,
    dir_cache: Arc<DashMap<String, String>>,
    copy_dir: Arc<Mutex<String>>,
    session_ttl: Arc<Mutex<Duration>>,
    copy_ttl: Arc<Mutex<Duration>>,
    copy_poll_delay: Duration,
}

impl Default for CoPlayManager {
    fn default() -> Self {
        Self::new(
            DEFAULT_COPLAY_COPY_DIR.to_owned(),
            Duration::from_secs(14400),
        )
    }
}

impl CoPlayManager {
    pub fn new(copy_dir: impl Into<String>, session_ttl: Duration) -> Self {
        let dir = copy_dir.into();
        let copy_dir = if dir.trim().is_empty() {
            DEFAULT_COPLAY_COPY_DIR.to_owned()
        } else {
            dir.trim().to_owned()
        };
        let ttl = if session_ttl.is_zero() {
            Duration::from_secs(14400)
        } else {
            session_ttl
        };
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            copies: Arc::new(Mutex::new(HashMap::new())),
            dir_cache: Arc::new(DashMap::new()),
            copy_dir: Arc::new(Mutex::new(copy_dir)),
            session_ttl: Arc::new(Mutex::new(ttl)),
            copy_ttl: Arc::new(Mutex::new(COPLAY_COPY_TTL)),
            copy_poll_delay: Duration::from_millis(500),
        }
    }

    pub fn with_copy_ttl(self, ttl: Duration) -> Self {
        *self.copy_ttl.lock() = if ttl.is_zero() { COPLAY_COPY_TTL } else { ttl };
        self
    }

    pub fn with_poll_delay(mut self, delay: Duration) -> Self {
        self.copy_poll_delay = delay;
        self
    }

    pub fn configure(&self, copy_dir: impl Into<String>, session_ttl: Duration) {
        let dir = copy_dir.into();
        *self.copy_dir.lock() = if dir.trim().is_empty() {
            DEFAULT_COPLAY_COPY_DIR.to_owned()
        } else {
            dir.trim().to_owned()
        };
        if !session_ttl.is_zero() {
            *self.session_ttl.lock() = session_ttl;
        }
    }

    /// Count currently active (non-expired) CoPlay sessions for a given cloud path / key.
    pub fn active_sessions(&self, path: &str) -> usize {
        let now = Instant::now();
        let norm = clean_115_path(path);
        let guard = self.sessions.lock();
        guard
            .values()
            .filter(|e| e.path() == norm && e.expires_at() > now)
            .count()
    }

    /// Fast lock-free-friendly lookup for an already-ready session for `(entry_name, path, client_ip)`
    /// so subsequent Range bursts reuse the assigned pick_code without hitting 115 `/category/get`.
    pub fn lookup_ready_session(
        &self,
        entry_name: &str,
        path: &str,
        client_ip: &str,
    ) -> Option<CoPlaySession> {
        let now = Instant::now();
        let norm = clean_115_path(path);
        let key = coplay_session_key(entry_name, &norm, client_ip);
        let guard = self.sessions.lock();
        match guard.get(&key) {
            Some(SessionEntry::Ready(s)) if s.expires_at > now => Some(s.clone()),
            _ => None,
        }
    }

    pub fn stats(&self) -> CoPlayStats {
        CoPlayStats {
            active_sessions: self.sessions.lock().len(),
            scheduled_cleanups: self.copies.lock().len(),
            cached_dirs: self.dir_cache.len(),
        }
    }

    pub fn clear_caches(&self) {
        self.sessions.lock().clear();
        self.dir_cache.clear();
    }

    /// Assign or reuse a CoPlay playback slot for `(path115, client_ip)`.
    pub async fn assign_session<D: CoPlayFileOperator + ?Sized>(
        &self,
        drv: &D,
        path115: &str,
        client_ip: &str,
        source: &VfsFile,
    ) -> Result<CoPlaySession> {
        if source.id.trim().is_empty() {
            return Err(HexError::InvalidInput("source file id is empty".into()));
        }
        let cloned = source.clone();
        self.assign_session_inner(
            drv,
            path115,
            client_ip,
            &source.pick_code,
            &source.name,
            || async move { Ok(cloned) },
        )
        .await
    }

    /// Assign or reuse a CoPlay playback slot for `(path115, client_ip)`, lazily resolving
    /// source file metadata via `load_source` **only** when a 2nd+ concurrent viewer IP claims
    /// `slot > 0` and actually needs a cloud copy.
    ///
    /// Single-viewer playback (`slot == 0`) reserves its slot purely in memory with **0**
    /// upstream metadata (`GET /category/get`) requests.
    pub async fn assign_session_with_loader<D, F, Fut>(
        &self,
        drv: &D,
        path115: &str,
        client_ip: &str,
        source_pick_code: &str,
        load_source: F,
    ) -> Result<CoPlaySession>
    where
        D: CoPlayFileOperator + ?Sized,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<VfsFile>>,
    {
        if source_pick_code.trim().is_empty() {
            return Err(HexError::InvalidInput("source pick_code is empty".into()));
        }
        self.assign_session_inner(drv, path115, client_ip, source_pick_code, "", load_source)
            .await
    }

    async fn assign_session_inner<D, F, Fut>(
        &self,
        drv: &D,
        path115: &str,
        client_ip: &str,
        source_pick_code: &str,
        source_file_name: &str,
        load_source: F,
    ) -> Result<CoPlaySession>
    where
        D: CoPlayFileOperator + ?Sized,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<VfsFile>>,
    {
        let clean_source_path = clean_115_path(path115);
        let entry_name = drv.account_name().to_owned();
        let session_key = coplay_session_key(&entry_name, &clean_source_path, client_ip);
        let ttl = *self.session_ttl.lock();

        let action = {
            let now = Instant::now();
            let mut guard = self.sessions.lock();

            if let Some(existing) = guard.get_mut(&session_key) {
                if now < existing.expires_at()
                    && (entry_name.is_empty()
                        || existing.entry_name().is_empty()
                        || existing.entry_name() == entry_name)
                {
                    match existing {
                        SessionEntry::Ready(s) => {
                            s.expires_at = now + ttl;
                            SlotAction::Return(s.clone())
                        }
                        SessionEntry::Initializing { notify, result, .. } => {
                            SlotAction::Wait(notify.clone(), result.clone())
                        }
                    }
                } else {
                    guard.remove(&session_key);
                    Self::allocate_new_slot(
                        &mut guard,
                        now,
                        ttl,
                        &session_key,
                        &clean_source_path,
                        client_ip,
                        &entry_name,
                        source_pick_code,
                        source_file_name,
                    )
                }
            } else {
                Self::allocate_new_slot(
                    &mut guard,
                    now,
                    ttl,
                    &session_key,
                    &clean_source_path,
                    client_ip,
                    &entry_name,
                    source_pick_code,
                    source_file_name,
                )
            }
        };

        match action {
            SlotAction::Return(session) => Ok(session),
            SlotAction::Wait(notify, result_slot) => {
                // Register waiter BEFORE checking `result_slot` so notify_waiters() cannot be missed.
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(res) = result_slot.lock().clone() {
                    return res.map_err(HexError::Other);
                }
                notified.await;
                let res = result_slot
                    .lock()
                    .clone()
                    .unwrap_or_else(|| Err("coplay session initialization cancelled".into()));
                res.map_err(HexError::Other)
            }
            SlotAction::Create {
                slot,
                notify,
                result_slot,
            } => {
                // RAII cancellation guard: if this task is dropped/cancelled mid-load or mid-copy,
                // evict the Initializing placeholder and wake all waiting requests.
                struct CoPlayInitGuard {
                    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
                    session_key: String,
                    notify: Arc<Notify>,
                    result_slot: Arc<Mutex<Option<std::result::Result<CoPlaySession, String>>>>,
                    disarmed: bool,
                }
                impl Drop for CoPlayInitGuard {
                    fn drop(&mut self) {
                        if !self.disarmed {
                            {
                                let mut res = self.result_slot.lock();
                                if res.is_none() {
                                    *res =
                                        Some(Err("coplay session initialization cancelled".into()));
                                }
                            }
                            self.sessions.lock().remove(&self.session_key);
                            self.notify.notify_waiters();
                        }
                    }
                }

                let mut init_guard = CoPlayInitGuard {
                    sessions: self.sessions.clone(),
                    session_key: session_key.clone(),
                    notify: notify.clone(),
                    result_slot: result_slot.clone(),
                    disarmed: false,
                };

                let copy_res = match load_source().await {
                    Ok(source) if !source.id.trim().is_empty() => {
                        self.ensure_copy(drv, &clean_source_path, slot, &source)
                            .await
                    }
                    Ok(_) => Err(HexError::InvalidInput("source file id is empty".into())),
                    Err(err) => Err(err),
                };
                match copy_res {
                    Ok((clone_path, clone_file)) => {
                        let ready = CoPlaySession {
                            path: clean_source_path,
                            client_ip: client_ip.to_owned(),
                            entry_name,
                            slot,
                            clone_path,
                            pick_code: clone_file.pick_code,
                            file_name: clone_file.name,
                            expires_at: Instant::now() + ttl,
                        };
                        *result_slot.lock() = Some(Ok(ready.clone()));
                        self.sessions
                            .lock()
                            .insert(session_key, SessionEntry::Ready(ready.clone()));
                        init_guard.disarmed = true;
                        notify.notify_waiters();
                        Ok(ready)
                    }
                    Err(err) => {
                        *result_slot.lock() = Some(Err(err.to_string()));
                        self.sessions.lock().remove(&session_key);
                        init_guard.disarmed = true;
                        notify.notify_waiters();
                        Err(err)
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn allocate_new_slot(
        guard: &mut HashMap<String, SessionEntry>,
        now: Instant,
        ttl: Duration,
        session_key: &str,
        clean_source_path: &str,
        client_ip: &str,
        entry_name: &str,
        source_pick_code: &str,
        source_file_name: &str,
    ) -> SlotAction {
        // Evict expired sessions and collect used slots for this (account, path).
        let mut used_slots = HashSet::new();
        guard.retain(|_, session| {
            if now >= session.expires_at() {
                return false;
            }
            if session.path() == clean_source_path && session.entry_name() == entry_name {
                used_slots.insert(session.slot());
            }
            true
        });

        let mut slot = 0usize;
        while used_slots.contains(&slot) {
            slot += 1;
        }

        if slot == 0 {
            let session = CoPlaySession {
                path: clean_source_path.to_owned(),
                client_ip: client_ip.to_owned(),
                entry_name: entry_name.to_owned(),
                slot: 0,
                clone_path: String::new(),
                pick_code: source_pick_code.to_owned(),
                file_name: source_file_name.to_owned(),
                expires_at: now + ttl,
            };
            guard.insert(session_key.to_owned(), SessionEntry::Ready(session.clone()));
            return SlotAction::Return(session);
        }

        let notify = Arc::new(Notify::new());
        let result_slot = Arc::new(Mutex::new(None));
        guard.insert(
            session_key.to_owned(),
            SessionEntry::Initializing {
                path: clean_source_path.to_owned(),
                entry_name: entry_name.to_owned(),
                slot,
                expires_at: now + ttl,
                notify: notify.clone(),
                result: result_slot.clone(),
            },
        );
        SlotAction::Create {
            slot,
            notify,
            result_slot,
        }
    }

    async fn ensure_copy<D: CoPlayFileOperator + ?Sized>(
        &self,
        drv: &D,
        source_path: &str,
        slot: usize,
        source: &VfsFile,
    ) -> Result<(String, VfsFile)> {
        let parent_path = Path::new(source_path)
            .parent()
            .and_then(|p| p.to_str())
            .map(clean_115_path)
            .unwrap_or_default();
        let copy_dir = self.copy_dir.lock().clone();
        let target_dir_path = if parent_path.is_empty() {
            clean_115_path(&copy_dir)
        } else {
            clean_115_path(&format!("{copy_dir}/{parent_path}"))
        };

        let target_dir_id = self.get_or_create_dir(drv, &target_dir_path).await?;
        let existing_files = drv.list_files(&target_dir_id).await?;
        let existing_ids: HashSet<String> = existing_files
            .iter()
            .filter(|f| !f.id.is_empty())
            .map(|f| f.id.clone())
            .collect();

        let clone_name = coplay_clone_name(&source.name, slot);
        let clone_path = clean_115_path(&format!("{target_dir_path}/{clone_name}"));
        let copy_ttl = *self.copy_ttl.lock();

        if let Some(existing) = find_coplay_copy(&existing_files, &clone_name, source)
            && !existing.pick_code.is_empty()
        {
            self.schedule_copy_cleanup(drv.account_name(), &existing.id, &clone_path, copy_ttl);
            return Ok((clone_path, existing));
        }

        drv.copy(&target_dir_id, std::slice::from_ref(&source.id))
            .await
            .map_err(|e| HexError::Other(format!("coplay copy source failed: {e}")))?;

        let mut copied = self
            .find_new_copied_source(drv, &target_dir_id, source, &existing_ids)
            .await?;

        if copied.name != clone_name {
            drv.rename(&copied.id, &clone_name)
                .await
                .map_err(|e| HexError::Other(format!("coplay rename copied file failed: {e}")))?;
            copied.name = clone_name;
        }

        if copied.pick_code.is_empty()
            && let Ok(refreshed) = drv.get_file_by_path(&clone_path).await
        {
            copied = refreshed;
        }

        if copied.pick_code.is_empty() {
            return Err(HexError::Other(format!(
                "coplay copy has empty pick_code: {clone_path}"
            )));
        }

        self.schedule_copy_cleanup(drv.account_name(), &copied.id, &clone_path, copy_ttl);
        Ok((clone_path, copied))
    }

    async fn find_new_copied_source<D: CoPlayFileOperator + ?Sized>(
        &self,
        drv: &D,
        target_dir_id: &str,
        source: &VfsFile,
        existing_ids: &HashSet<String>,
    ) -> Result<VfsFile> {
        let mut last_err = None;
        for attempt in 0..6u32 {
            if attempt > 0 && !self.copy_poll_delay.is_zero() {
                tokio::time::sleep(self.copy_poll_delay * attempt).await;
            }
            match drv.list_files(target_dir_id).await {
                Ok(files) => {
                    for file in files {
                        if file.id == source.id || existing_ids.contains(&file.id) {
                            continue;
                        }
                        if file_matches_source(&file, source) {
                            return Ok(file);
                        }
                    }
                }
                Err(e) => {
                    if e.is_rate_limited_or_risk() || e.is_auth() {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }
        if let Some(err) = last_err {
            Err(HexError::Other(format!("find copied source failed: {err}")))
        } else {
            Err(HexError::NotFound("copied source not found".into()))
        }
    }

    pub async fn get_or_create_dir<D: CoPlayFileOperator + ?Sized>(
        &self,
        drv: &D,
        dir_path: &str,
    ) -> Result<String> {
        let clean_path = clean_115_path(dir_path);
        if clean_path.is_empty() {
            return Ok("0".to_owned());
        }
        let prefix = if drv.account_name().is_empty() {
            "coplay"
        } else {
            drv.account_name()
        };
        let full_key = format!("{prefix}|{clean_path}");
        if let Some(cached) = self.dir_cache.get(&full_key) {
            return Ok(cached.value().clone());
        }

        let mut current_dir_id = "0".to_owned();
        let mut current_path = String::new();
        for part in clean_path.split('/').filter(|p| !p.is_empty()) {
            if current_path.is_empty() {
                current_path.push_str(part);
            } else {
                current_path.push('/');
                current_path.push_str(part);
            }
            let part_key = format!("{prefix}|{current_path}");
            if let Some(cached) = self.dir_cache.get(&part_key) {
                current_dir_id = cached.value().clone();
                continue;
            }
            let files = drv.list_files(&current_dir_id).await?;
            let next_id =
                if let Some(found) = files.into_iter().find(|f| f.is_dir && f.name == part) {
                    found.id
                } else {
                    let created = drv.make_dir(&current_dir_id, part).await?;
                    created.id
                };
            current_dir_id = next_id;
            self.dir_cache.insert(part_key, current_dir_id.clone());
        }
        Ok(current_dir_id)
    }

    pub fn schedule_copy_cleanup(
        &self,
        entry_name: &str,
        file_id: &str,
        path: &str,
        ttl: Duration,
    ) {
        if file_id.trim().is_empty() {
            return;
        }
        let ttl = if ttl.is_zero() { COPLAY_COPY_TTL } else { ttl };
        let key = coplay_copy_key(entry_name, file_id);
        self.copies.lock().insert(
            key,
            CoPlayCopyExpiry {
                entry_name: entry_name.to_owned(),
                file_id: file_id.to_owned(),
                path: path.to_owned(),
                expires_at: Instant::now() + ttl,
            },
        );
    }

    pub fn remove_sessions_for_copy(&self, clone_path: &str) {
        self.remove_sessions_for_account_copy("", clone_path);
    }

    pub fn remove_sessions_for_account_copy(&self, entry_name: &str, clone_path: &str) {
        if clone_path.is_empty() {
            return;
        }
        self.sessions.lock().retain(|_, entry| match entry {
            SessionEntry::Ready(s) => {
                !(s.clone_path == clone_path
                    && (entry_name.is_empty() || s.entry_name == entry_name))
            }
            SessionEntry::Initializing { .. } => true,
        });
    }

    /// Delete all expired temporary CoPlay clones using the caller's account resolver.
    /// Groups deletions by account and batches up to 50 file IDs per `/rb/delete` request.
    /// Failed chunks are rescheduled for retry in 1 hour; rate-limit/risk/auth errors abort
    /// remaining chunks for that account immediately.
    pub async fn clean_expired_copies<F, D>(&self, resolve_driver: F) -> usize
    where
        F: Fn(&str) -> Option<Arc<D>>,
        D: CoPlayFileOperator + ?Sized,
    {
        let now = Instant::now();
        let expired: Vec<CoPlayCopyExpiry> = {
            let mut guard = self.copies.lock();
            let due_keys: Vec<String> = guard
                .iter()
                .filter(|(_, item)| now >= item.expires_at)
                .map(|(k, _)| k.clone())
                .collect();
            due_keys
                .into_iter()
                .filter_map(|k| guard.remove(&k))
                .collect()
        };

        let mut by_account: HashMap<String, Vec<CoPlayCopyExpiry>> = HashMap::new();
        for item in expired {
            by_account
                .entry(item.entry_name.clone())
                .or_default()
                .push(item);
        }

        let mut deleted_count = 0usize;
        for (entry_name, items) in by_account {
            let Some(driver) = resolve_driver(&entry_name) else {
                // Account removed from pool; drop record instead of leaking.
                continue;
            };
            let mut aborted_account = false;
            for chunk in items.chunks(COPLAY_DELETE_BATCH_SIZE) {
                if aborted_account {
                    for item in chunk {
                        self.schedule_copy_cleanup(
                            &item.entry_name,
                            &item.file_id,
                            &item.path,
                            COPLAY_RETRY_CLEANUP_TTL,
                        );
                    }
                    continue;
                }
                let ids: Vec<String> = chunk.iter().map(|i| i.file_id.clone()).collect();
                match driver.delete(&ids).await {
                    Ok(()) => {
                        deleted_count += chunk.len();
                        for item in chunk {
                            self.remove_sessions_for_account_copy(&item.entry_name, &item.path);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            account = %entry_name,
                            count = chunk.len(),
                            error = %err,
                            "failed to batch-delete expired coplay copies; scheduling 1h retry"
                        );
                        if err.is_rate_limited_or_risk() || err.is_auth() {
                            aborted_account = true;
                        }
                        for item in chunk {
                            self.schedule_copy_cleanup(
                                &item.entry_name,
                                &item.file_id,
                                &item.path,
                                COPLAY_RETRY_CLEANUP_TTL,
                            );
                        }
                    }
                }
            }
        }
        deleted_count
    }
}

enum SlotAction {
    Return(CoPlaySession),
    Wait(
        Arc<Notify>,
        Arc<Mutex<Option<std::result::Result<CoPlaySession, String>>>>,
    ),
    Create {
        slot: usize,
        notify: Arc<Notify>,
        result_slot: Arc<Mutex<Option<std::result::Result<CoPlaySession, String>>>>,
    },
}

pub fn clean_115_path(path: &str) -> String {
    let trimmed = path.trim().replace('\\', "/");
    let parts: Vec<&str> = trimmed
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    parts.join("/")
}

pub fn coplay_session_key(entry_name: &str, path115: &str, client_ip: &str) -> String {
    format!("{entry_name}|{path115}|{client_ip}")
}

pub fn coplay_copy_key(entry_name: &str, file_id: &str) -> String {
    format!("{entry_name}|{file_id}")
}

pub fn coplay_clone_name(name: &str, slot: usize) -> String {
    match name.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() => format!("{base} 复制{slot}.{ext}"),
        _ => format!("{name} 复制{slot}"),
    }
}

pub fn file_matches_source(candidate: &VfsFile, source: &VfsFile) -> bool {
    if !source.sha1.is_empty()
        && !candidate.sha1.is_empty()
        && candidate.sha1.eq_ignore_ascii_case(&source.sha1)
    {
        return true;
    }
    candidate.name == source.name && (source.size == 0 || candidate.size == source.size)
}

fn find_coplay_copy(files: &[VfsFile], clone_name: &str, source: &VfsFile) -> Option<VfsFile> {
    files
        .iter()
        .find(|f| f.name == clone_name && file_matches_source(f, source))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockCoPlayDriver {
        name: String,
        files_by_dir: Mutex<HashMap<String, Vec<VfsFile>>>,
        next_id: AtomicUsize,
        copy_calls: AtomicUsize,
        delete_calls: AtomicUsize,
        fail_delete: Mutex<bool>,
    }

    impl MockCoPlayDriver {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_owned(),
                files_by_dir: Mutex::new(HashMap::new()),
                next_id: AtomicUsize::new(100),
                copy_calls: AtomicUsize::new(0),
                delete_calls: AtomicUsize::new(0),
                fail_delete: Mutex::new(false),
            }
        }
    }

    #[async_trait]
    impl CoPlayFileOperator for MockCoPlayDriver {
        fn account_name(&self) -> &str {
            &self.name
        }

        async fn list_files(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
            Ok(self
                .files_by_dir
                .lock()
                .get(dir_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn get_file_by_path(&self, path: &str) -> Result<VfsFile> {
            let name = path.rsplit('/').next().unwrap_or(path);
            let map = self.files_by_dir.lock();
            for list in map.values() {
                if let Some(f) = list.iter().find(|f| f.name == name) {
                    return Ok(f.clone());
                }
            }
            Err(HexError::NotFound(path.to_owned()))
        }

        async fn make_dir(&self, parent_id: &str, dir_name: &str) -> Result<VfsFile> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst).to_string();
            let dir = VfsFile {
                id: id.clone(),
                parent_id: parent_id.to_owned(),
                name: dir_name.to_owned(),
                is_dir: true,
                ..Default::default()
            };
            self.files_by_dir
                .lock()
                .entry(parent_id.to_owned())
                .or_default()
                .push(dir.clone());
            Ok(dir)
        }

        async fn copy(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
            self.copy_calls.fetch_add(1, Ordering::SeqCst);
            let new_id = self.next_id.fetch_add(1, Ordering::SeqCst).to_string();
            let copied = VfsFile {
                id: new_id.clone(),
                parent_id: dst_dir_id.to_owned(),
                name: "Movie.mkv".to_owned(),
                size: 1024,
                sha1: "AABBCCDD".to_owned(),
                pick_code: format!("pc_{new_id}"),
                ..Default::default()
            };
            let _ = file_ids;
            self.files_by_dir
                .lock()
                .entry(dst_dir_id.to_owned())
                .or_default()
                .push(copied);
            Ok(())
        }

        async fn rename(&self, file_id: &str, new_name: &str) -> Result<()> {
            let mut map = self.files_by_dir.lock();
            for list in map.values_mut() {
                if let Some(f) = list.iter_mut().find(|f| f.id == file_id) {
                    f.name = new_name.to_owned();
                    return Ok(());
                }
            }
            Err(HexError::NotFound(file_id.to_owned()))
        }

        async fn delete(&self, file_ids: &[String]) -> Result<()> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_delete.lock() {
                return Err(HexError::Network("simulated delete failure".into()));
            }
            let mut map = self.files_by_dir.lock();
            for list in map.values_mut() {
                list.retain(|f| !file_ids.contains(&f.id));
            }
            Ok(())
        }
    }

    #[test]
    fn formats_coplay_clone_name_matching_go() {
        assert_eq!(
            coplay_clone_name("Movie.2024.mkv", 1),
            "Movie.2024 复制1.mkv"
        );
        assert_eq!(coplay_clone_name("noext", 2), "noext 复制2");
    }

    #[tokio::test]
    async fn assigns_slot_zero_then_clones_distinct_slots_and_cleans_up() {
        let mgr = CoPlayManager::new(DEFAULT_COPLAY_COPY_DIR, Duration::from_secs(3600))
            .with_copy_ttl(Duration::from_millis(10))
            .with_poll_delay(Duration::from_millis(1));
        let drv = Arc::new(MockCoPlayDriver::new("acc1"));
        let src = VfsFile {
            id: "1".into(),
            name: "Movie.mkv".into(),
            size: 1024,
            sha1: "aabbccdd".into(),
            pick_code: "pc_orig".into(),
            ..Default::default()
        };

        // First client IP gets slot 0 (no copy API call).
        let s0 = mgr
            .assign_session(drv.as_ref(), "/Movies/Movie.mkv", "10.0.0.1", &src)
            .await
            .unwrap();
        assert_eq!(s0.slot, 0);
        assert_eq!(s0.pick_code, "pc_orig");
        assert_eq!(drv.copy_calls.load(Ordering::SeqCst), 0);

        // Fast lookup_ready_session MUST immediately hit with unified key format.
        let fast_s0 = mgr
            .lookup_ready_session("acc1", "/Movies/Movie.mkv", "10.0.0.1")
            .expect("slot 0 session must hit lookup_ready_session");
        assert_eq!(fast_s0.pick_code, "pc_orig");

        // Same IP reuses slot 0.
        let s0_again = mgr
            .assign_session(drv.as_ref(), "/Movies/Movie.mkv", "10.0.0.1", &src)
            .await
            .unwrap();
        assert_eq!(s0_again.slot, 0);

        // Second IP gets slot 1 -> triggers 1 copy + rename to "Movie 复制1.mkv".
        let s1 = mgr
            .assign_session(drv.as_ref(), "/Movies/Movie.mkv", "10.0.0.2", &src)
            .await
            .unwrap();
        assert_eq!(s1.slot, 1);
        assert_eq!(s1.file_name, "Movie 复制1.mkv");
        assert_eq!(s1.clone_path, "同播复制缓存/Movies/Movie 复制1.mkv");
        assert_ne!(s1.pick_code, "pc_orig");
        assert_eq!(drv.copy_calls.load(Ordering::SeqCst), 1);

        let fast_s1 = mgr
            .lookup_ready_session("acc1", "/Movies/Movie.mkv", "10.0.0.2")
            .expect("slot 1 session must hit lookup_ready_session");
        assert_eq!(fast_s1.pick_code, s1.pick_code);

        // Wait for copy TTL and trigger cleanup.
        tokio::time::sleep(Duration::from_millis(20)).await;
        *drv.fail_delete.lock() = true;
        let failed_del = mgr
            .clean_expired_copies(|name| (name == "acc1").then(|| drv.clone()))
            .await;
        assert_eq!(failed_del, 0);
        assert_eq!(mgr.stats().scheduled_cleanups, 1); // rescheduled for 1h retry

        // Schedule 2 more expired copies on same account to verify batched deletion (1 call for 3 IDs).
        mgr.schedule_copy_cleanup("acc1", "extra_1", "p/e1.mkv", Duration::from_secs(1));
        mgr.schedule_copy_cleanup("acc1", "extra_2", "p/e2.mkv", Duration::from_secs(1));
        *drv.fail_delete.lock() = false;
        for item in mgr.copies.lock().values_mut() {
            item.expires_at = Instant::now() - Duration::from_secs(1);
        }
        let calls_before = drv.delete_calls.load(Ordering::SeqCst);
        let ok_del = mgr
            .clean_expired_copies(|name| (name == "acc1").then(|| drv.clone()))
            .await;
        assert_eq!(ok_del, 3);
        assert_eq!(
            drv.delete_calls.load(Ordering::SeqCst) - calls_before,
            1,
            "all expired copies for the same account must be deleted in a single batch call"
        );
        assert_eq!(mgr.stats().scheduled_cleanups, 0);
    }

    #[tokio::test]
    async fn assign_session_with_loader_skips_metadata_fetch_for_single_viewer() {
        let mgr = CoPlayManager::new(DEFAULT_COPLAY_COPY_DIR, Duration::from_secs(3600))
            .with_poll_delay(Duration::from_millis(1));
        let drv = Arc::new(MockCoPlayDriver::new("acc1"));
        let loader_calls = Arc::new(AtomicUsize::new(0));

        // 1. First viewer IP (slot 0) must NOT invoke load_source (0 category/get calls).
        let lc = loader_calls.clone();
        let s0 = mgr
            .assign_session_with_loader(
                drv.as_ref(),
                "/Movies/Movie.mkv",
                "10.0.0.1",
                "pc_orig",
                move || {
                    let lc = lc.clone();
                    async move {
                        lc.fetch_add(1, Ordering::SeqCst);
                        Ok(VfsFile {
                            id: "1".into(),
                            name: "Movie.mkv".into(),
                            size: 1024,
                            sha1: "aabbccdd".into(),
                            pick_code: "pc_orig".into(),
                            ..Default::default()
                        })
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(s0.slot, 0);
        assert_eq!(s0.pick_code, "pc_orig");
        assert_eq!(
            loader_calls.load(Ordering::SeqCst),
            0,
            "single-viewer slot 0 must not call metadata loader"
        );
        assert_eq!(drv.copy_calls.load(Ordering::SeqCst), 0);

        // 2. Loader failure for 2nd concurrent IP must fail cleanly without leaving stuck session.
        let lc_err = loader_calls.clone();
        let err = mgr
            .assign_session_with_loader(
                drv.as_ref(),
                "/Movies/Movie.mkv",
                "10.0.0.2",
                "pc_orig",
                move || {
                    let lc = lc_err.clone();
                    async move {
                        lc.fetch_add(1, Ordering::SeqCst);
                        Err(HexError::Network("simulated category/get failure".into()))
                    }
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated category/get failure"));
        assert_eq!(loader_calls.load(Ordering::SeqCst), 1);
        assert!(
            mgr.lookup_ready_session("acc1", "/Movies/Movie.mkv", "10.0.0.2")
                .is_none(),
            "failed slot initialization must be evicted"
        );

        // 3. Retry for 2nd concurrent IP succeeds: calls loader once and creates CoPlay clone.
        let lc_ok = loader_calls.clone();
        let s1 = mgr
            .assign_session_with_loader(
                drv.as_ref(),
                "/Movies/Movie.mkv",
                "10.0.0.2",
                "pc_orig",
                move || {
                    let lc = lc_ok.clone();
                    async move {
                        lc.fetch_add(1, Ordering::SeqCst);
                        Ok(VfsFile {
                            id: "1".into(),
                            name: "Movie.mkv".into(),
                            size: 1024,
                            sha1: "aabbccdd".into(),
                            pick_code: "pc_orig".into(),
                            ..Default::default()
                        })
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(s1.slot, 1);
        assert_ne!(s1.pick_code, "pc_orig");
        assert_eq!(s1.file_name, "Movie 复制1.mkv");
        assert_eq!(loader_calls.load(Ordering::SeqCst), 2);
        assert_eq!(drv.copy_calls.load(Ordering::SeqCst), 1);
    }
}
