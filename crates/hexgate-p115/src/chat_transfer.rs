//! 115 cross-account batch chat transfer (`pmsg.115.com`) ported 1:1 from Go `chat_transfer.go`
//! and `executeChatBatchCopy` (`actions.go`).
//!
//! Used by `filemanager` `115/rapid-transfer` as the preferred fast path for cross-account
//! file/folder copying (up to 115 nodes / 50 folders per chat message), falling back to SHA-1
//! rapid transfer when chat transfer fails or hits the daily send limit (`43400012`).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexgate_core::vfs::{StorageDriver, VfsFile};
use hexgate_core::{HexError, Result};
use reqwest::Method;
use reqwest::header::{
    ACCEPT, CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, ORIGIN, REFERER, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::debug::{Debug115Event, is_debug_115_enabled, record_debug_115_event};
use crate::driver::Driver115;
use crate::sdk::is_deterministic_cookie_failure_code;

pub const CHAT_PMSG_BASE_URL: &str = "https://pmsg.115.com";
pub const CHAT_SEND_PATH: &str = "/api/1.0/web/1.0/chat/send";
pub const CHAT_FORWARD_PATH: &str = "/api/1.0/web/26.0/chat/m_send";
pub const CHAT_RECEIVE_PATH: &str = "/api/1.0/web/26.0/chat_history/receive_files";
pub const CHAT_HISTORY_PATH: &str = "/api/1.0/web/1.0/chat_history/ls";

pub const CHAT_BATCH_MAX_NODES: usize = 115;
pub const CHAT_BATCH_MAX_FOLDERS: usize = 50;
pub const CHAT_SEND_LIMIT_CODE: i64 = 43400012;

const CHAT_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const CHAT_HISTORY_MAX_ATTEMPTS: usize = 5;
const DEFAULT_HISTORY_POLL_BASE_DELAY: Duration = Duration::from_millis(500);

/// Lightweight cooperative cancellation token for long-running batch chat transfers.
#[derive(Clone, Default)]
pub struct ChatCancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl ChatCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Result of a single `chat/send` API call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSendResult {
    pub mid: String,
    pub snap_ids: Vec<String>,
}

/// Optional partial file/folder filter for `chat_history/receive_files`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatReceiveParts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_ids: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_ids: Option<Value>,
}

/// Request payload for cross-account batch chat transfer.
#[derive(Clone)]
pub struct ChatTransferRequest {
    pub source: Arc<Driver115>,
    pub target: Arc<Driver115>,
    pub files: Vec<VfsFile>,
    pub target_dir_id: String,
    /// Pre-fetched target directory entries to deduplicate without an extra `list_dir` call.
    pub existing_target_files: Option<Vec<VfsFile>>,
    /// When `true` and `existing_target_files` is `None`, queries `target.list_dir(&target_dir_id)`
    /// once before sending to skip identical existing files and detect name conflicts.
    pub check_target_existing: bool,
}

impl ChatTransferRequest {
    pub fn new(
        source: Arc<Driver115>,
        target: Arc<Driver115>,
        files: Vec<VfsFile>,
        target_dir_id: impl Into<String>,
    ) -> Self {
        Self {
            source,
            target,
            files,
            target_dir_id: target_dir_id.into(),
            existing_target_files: None,
            check_target_existing: true,
        }
    }
}

/// Live progress snapshot emitted via callback during batch chat transfer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatTransferProgress {
    pub total_items: usize,
    pub processed_items: usize,
    pub transferred_items: usize,
    pub existed_items: usize,
    pub total_batches: usize,
    pub completed_batches: usize,
    pub current_batch_size: usize,
    pub phase: String,
    pub message: String,
}

/// Summary returned upon completion (or cooperative cancellation) of a batch chat transfer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatTransferResult {
    pub total_items: usize,
    pub transferred: usize,
    pub existed: usize,
    pub batches_sent: usize,
    pub mids: Vec<String>,
    pub cancelled: bool,
    pub send_limit_reached: bool,
}

/// Returns true if an error indicates 115's daily chat file send limit (`43400012`) was reached,
/// signaling callers to fall back to SHA-1 rapid transfer immediately.
pub fn is_chat_send_limit_error(err: &HexError) -> bool {
    if matches!(err, HexError::Upstream { code, .. } if *code == CHAT_SEND_LIMIT_CODE) {
        return true;
    }
    let msg = err.to_string();
    msg.contains("43400012")
        || msg.contains("次数已达上限")
        || msg.contains("明天再试")
        || msg.contains("chat send daily limit")
}

/// Normalize a 115 contact/user ID by trimming whitespace and stripping any `_...` device suffix.
pub fn normalize_chat_contact_id(value: &str) -> String {
    value
        .trim()
        .split_once('_')
        .map(|(head, _)| head)
        .unwrap_or(value.trim())
        .trim()
        .to_owned()
}

/// Split entries into batches respecting 115 chat limits: max 115 total nodes and max 50 folders per batch.
pub fn split_chat_batch_entries(entries: &[VfsFile]) -> Vec<Vec<VfsFile>> {
    let mut batches = Vec::new();
    let mut current: Vec<VfsFile> = Vec::new();
    let mut folders = 0usize;

    for entry in entries {
        let is_dir = entry.is_dir;
        if !current.is_empty()
            && (current.len() >= CHAT_BATCH_MAX_NODES
                || (is_dir && folders >= CHAT_BATCH_MAX_FOLDERS))
        {
            batches.push(std::mem::take(&mut current));
            folders = 0;
        }
        current.push(entry.clone());
        if is_dir {
            folders += 1;
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Cross-account 115 chat batch transfer client built on `pmsg.115.com`.
/// All HTTP calls honor each `Driver115`'s Wave 5 per-UID rate limiter, daily budget, WAF
/// detection, and `CookieFailureHook`.
#[derive(Clone)]
pub struct ChatTransferClient {
    base_url: String,
    history_poll_base_delay: Duration,
}

impl Default for ChatTransferClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatTransferClient {
    pub fn new() -> Self {
        Self {
            base_url: CHAT_PMSG_BASE_URL.to_owned(),
            history_poll_base_delay: DEFAULT_HISTORY_POLL_BASE_DELAY,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        let trimmed = base_url.into().trim().trim_end_matches('/').to_owned();
        if !trimmed.is_empty() {
            self.base_url = trimmed;
        }
        self
    }

    pub fn with_history_poll_delay(mut self, base_delay: Duration) -> Self {
        self.history_poll_base_delay = base_delay;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Execute a full cross-account batch chat transfer without callbacks.
    pub async fn transfer(&self, req: &ChatTransferRequest) -> Result<ChatTransferResult> {
        self.transfer_with_callbacks::<fn(ChatTransferProgress)>(req, None, None)
            .await
    }

    /// Execute a cross-account batch chat transfer with optional cooperative cancellation
    /// and per-phase progress reporting.
    pub async fn transfer_with_callbacks<F>(
        &self,
        req: &ChatTransferRequest,
        cancel: Option<&ChatCancelToken>,
        mut on_progress: Option<F>,
    ) -> Result<ChatTransferResult>
    where
        F: FnMut(ChatTransferProgress),
    {
        let total_items = req.files.len();
        if total_items == 0 {
            return Err(HexError::InvalidInput(
                "chat transfer files list is empty".into(),
            ));
        }
        let target_dir_id = req.target_dir_id.trim();
        if target_dir_id.is_empty() {
            return Err(HexError::InvalidInput("target_dir_id is required".into()));
        }

        let mut result = ChatTransferResult {
            total_items,
            ..Default::default()
        };

        if cancel.is_some_and(ChatCancelToken::is_cancelled) {
            result.cancelled = true;
            emit_progress(
                &mut on_progress,
                ChatTransferProgress {
                    total_items,
                    phase: "cancelled".into(),
                    message: "chat transfer cancelled before start".into(),
                    ..Default::default()
                },
            );
            return Ok(result);
        }

        emit_progress(
            &mut on_progress,
            ChatTransferProgress {
                total_items,
                phase: "checking".into(),
                message: "checking target directory for existing files".into(),
                ..Default::default()
            },
        );

        let target_children = if let Some(ref preloaded) = req.existing_target_files {
            preloaded.clone()
        } else if req.check_target_existing {
            req.target.list_dir(target_dir_id).await?
        } else {
            Vec::new()
        };

        let existing_by_name: HashMap<&str, &VfsFile> = target_children
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();

        let mut pending = Vec::with_capacity(total_items);
        for entry in &req.files {
            if entry.is_dir {
                pending.push(entry.clone());
                continue;
            }
            if let Some(child) = existing_by_name.get(entry.name.as_str()) {
                if !child.is_dir
                    && !entry.sha1.trim().is_empty()
                    && child.sha1.trim().eq_ignore_ascii_case(entry.sha1.trim())
                {
                    result.existed += 1;
                    continue;
                }
                return Err(HexError::InvalidInput(format!(
                    "target directory already contains conflicting item: {}",
                    entry.name
                )));
            }
            pending.push(entry.clone());
        }

        if pending.is_empty() {
            emit_progress(
                &mut on_progress,
                ChatTransferProgress {
                    total_items,
                    processed_items: total_items,
                    transferred_items: 0,
                    existed_items: result.existed,
                    phase: "completed".into(),
                    message: "all items already exist in target directory".into(),
                    ..Default::default()
                },
            );
            return Ok(result);
        }

        let source_uid = resolve_driver_user_id(&req.source).await?;
        let target_uid = resolve_driver_user_id(&req.target).await?;
        let batches = split_chat_batch_entries(&pending);
        let total_batches = batches.len();

        for (batch_idx, batch) in batches.into_iter().enumerate() {
            if cancel.is_some_and(ChatCancelToken::is_cancelled) {
                result.cancelled = true;
                emit_progress(
                    &mut on_progress,
                    ChatTransferProgress {
                        total_items,
                        processed_items: result.existed + result.transferred,
                        transferred_items: result.transferred,
                        existed_items: result.existed,
                        total_batches,
                        completed_batches: batch_idx,
                        current_batch_size: 0,
                        phase: "cancelled".into(),
                        message: format!(
                            "chat transfer cancelled after {batch_idx}/{total_batches} batches"
                        ),
                    },
                );
                return Ok(result);
            }

            let batch_len = batch.len();
            emit_progress(
                &mut on_progress,
                ChatTransferProgress {
                    total_items,
                    processed_items: result.existed + result.transferred,
                    transferred_items: result.transferred,
                    existed_items: result.existed,
                    total_batches,
                    completed_batches: batch_idx,
                    current_batch_size: batch_len,
                    phase: "sending".into(),
                    message: format!(
                        "sending batch {}/{total_batches} ({batch_len} items)",
                        batch_idx + 1
                    ),
                },
            );

            let send_res = match self.send_chat_files(&req.source, &target_uid, &batch).await {
                Ok(res) => res,
                Err(err) => {
                    if is_chat_send_limit_error(&err) {
                        result.send_limit_reached = true;
                    }
                    return Err(err);
                }
            };

            let snap_ids = if !send_res.snap_ids.is_empty() {
                send_res.snap_ids
            } else {
                self.chat_file_snap_ids(&req.target, &source_uid, &send_res.mid, cancel)
                    .await?
            };

            if cancel.is_some_and(ChatCancelToken::is_cancelled) {
                result.cancelled = true;
                emit_progress(
                    &mut on_progress,
                    ChatTransferProgress {
                        total_items,
                        processed_items: result.existed + result.transferred,
                        transferred_items: result.transferred,
                        existed_items: result.existed,
                        total_batches,
                        completed_batches: batch_idx,
                        current_batch_size: batch_len,
                        phase: "cancelled".into(),
                        message: "chat transfer cancelled before receive".into(),
                    },
                );
                return Ok(result);
            }

            emit_progress(
                &mut on_progress,
                ChatTransferProgress {
                    total_items,
                    processed_items: result.existed + result.transferred,
                    transferred_items: result.transferred,
                    existed_items: result.existed,
                    total_batches,
                    completed_batches: batch_idx,
                    current_batch_size: batch_len,
                    phase: "receiving".into(),
                    message: format!(
                        "receiving batch {}/{total_batches} into dir {target_dir_id}",
                        batch_idx + 1
                    ),
                },
            );

            self.receive_chat_files(
                &req.target,
                &source_uid,
                &send_res.mid,
                &snap_ids,
                target_dir_id,
            )
            .await?;

            result.mids.push(send_res.mid);
            result.transferred += batch_len;
            result.batches_sent += 1;

            emit_progress(
                &mut on_progress,
                ChatTransferProgress {
                    total_items,
                    processed_items: result.existed + result.transferred,
                    transferred_items: result.transferred,
                    existed_items: result.existed,
                    total_batches,
                    completed_batches: batch_idx + 1,
                    current_batch_size: batch_len,
                    phase: if batch_idx + 1 == total_batches {
                        "completed".into()
                    } else {
                        "receiving".into()
                    },
                    message: format!(
                        "completed batch {}/{total_batches} (transferred={}, existed={})",
                        batch_idx + 1,
                        result.transferred,
                        result.existed
                    ),
                },
            );
        }

        Ok(result)
    }

    /// Send a batch of files/folders to `contact_id` via `POST /api/1.0/web/1.0/chat/send`.
    pub async fn send_chat_files(
        &self,
        source: &Driver115,
        contact_id: &str,
        files: &[VfsFile],
    ) -> Result<ChatSendResult> {
        let contact = normalize_chat_contact_id(contact_id);
        if contact.is_empty() {
            return Err(HexError::InvalidInput("chat contact_id is empty".into()));
        }
        if files.is_empty() {
            return Err(HexError::InvalidInput("no files to send via chat".into()));
        }
        let mut entries = Vec::with_capacity(files.len());
        for f in files {
            if f.pick_code.trim().is_empty() {
                return Err(HexError::InvalidInput(format!(
                    "source file missing pick_code: {}",
                    f.name
                )));
            }
            entries.push(chat_file_entry(f));
        }
        let message_json = serde_json::json!({ "file": entries }).to_string();
        let session_id = now_millis().to_string();
        let form = vec![
            ("contact_id".to_owned(), contact),
            ("message".to_owned(), message_json),
            ("from".to_owned(), "0".to_owned()),
            ("session_id".to_owned(), session_id),
        ];

        let parsed = self
            .chat_request(
                source,
                Method::POST,
                &self.endpoint(CHAT_SEND_PATH),
                Some(&form),
            )
            .await?;

        let mid = first_deep_string(&parsed, &["mid"]).unwrap_or_default();
        let snap_ids = collect_deep_strings(&parsed, &["snap_id", "snapId", "snapid", "snap_ids"]);
        if mid.is_empty() {
            return Err(HexError::Upstream {
                code: 0,
                message: "chat/send succeeded without returning mid".into(),
            });
        }
        Ok(ChatSendResult { mid, snap_ids })
    }

    /// Forward existing chat messages to one or more target contacts (`POST /api/1.0/web/26.0/chat/m_send`).
    pub async fn forward_chat_messages(
        &self,
        driver: &Driver115,
        from_contact_id: &str,
        target_contact_ids: &[String],
        mids: &[String],
    ) -> Result<()> {
        let from_id = normalize_chat_contact_id(from_contact_id);
        let targets: Vec<String> = target_contact_ids
            .iter()
            .map(|id| normalize_chat_contact_id(id))
            .filter(|id| !id.is_empty())
            .collect();
        let clean_mids: Vec<String> = mids
            .iter()
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty())
            .collect();
        if from_id.is_empty() || targets.is_empty() || clean_mids.is_empty() {
            return Err(HexError::InvalidInput(
                "incomplete chat forward parameters".into(),
            ));
        }
        let form = vec![
            ("contact_id".to_owned(), targets.join(",")),
            ("from".to_owned(), "0".to_owned()),
            ("session_id".to_owned(), now_millis().to_string()),
            ("from_contact".to_owned(), from_id),
            ("mids".to_owned(), clean_mids.join(",")),
        ];
        let parsed = self
            .chat_request(
                driver,
                Method::POST,
                &self.endpoint(CHAT_FORWARD_PATH),
                Some(&form),
            )
            .await?;
        if !chat_response_ok(&parsed) {
            return Err(HexError::Upstream {
                code: 0,
                message: format!("chat forward failed: {}", compact_json(&parsed)),
            });
        }
        Ok(())
    }

    /// List recent chat message IDs for a contact (`GET /api/1.0/web/1.0/chat_history/ls`).
    pub async fn recent_chat_message_ids(
        &self,
        driver: &Driver115,
        contact_id: &str,
        limit: usize,
    ) -> Result<Vec<String>> {
        let contact = normalize_chat_contact_id(contact_id);
        if contact.is_empty() {
            return Err(HexError::InvalidInput("chat contact_id is empty".into()));
        }
        let parsed = self
            .chat_history(driver, &contact, if limit == 0 { 20 } else { limit })
            .await?;
        let mut ids = Vec::new();
        for item in chat_history_items(&parsed, &contact) {
            if let Some(mid) = first_deep_string(item, &["mid", "message_id", "msg_id"]) {
                ids.push(mid);
            }
        }
        Ok(ids)
    }

    /// Poll `chat_history/ls` with bounded retries until `snap_ids` for `mid` appear.
    pub async fn chat_file_snap_ids(
        &self,
        driver: &Driver115,
        contact_id: &str,
        mid: &str,
        cancel: Option<&ChatCancelToken>,
    ) -> Result<Vec<String>> {
        let contact = normalize_chat_contact_id(contact_id);
        let mid = mid.trim();
        if contact.is_empty() || mid.is_empty() {
            return Err(HexError::InvalidInput(
                "chat contact_id or mid is empty".into(),
            ));
        }

        let mut last_err: Option<HexError> = None;
        for attempt in 0..CHAT_HISTORY_MAX_ATTEMPTS {
            if cancel.is_some_and(ChatCancelToken::is_cancelled) {
                return Err(HexError::Other("chat history poll cancelled".into()));
            }
            if attempt > 0 {
                let delay = self.history_poll_base_delay * (attempt as u32);
                if !delay.is_zero() {
                    if let Some(tok) = cancel {
                        tokio::select! {
                            _ = tok.cancelled() => {
                                return Err(HexError::Other("chat history poll cancelled".into()));
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                    } else {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
            match self.chat_history(driver, &contact, 30).await {
                Ok(parsed) => {
                    let snaps = snap_ids_for_mid(&parsed, &contact, mid);
                    if !snaps.is_empty() {
                        return Ok(snaps);
                    }
                }
                Err(err)
                    if err.is_rate_limited_or_risk()
                        || err.is_auth()
                        || matches!(
                            err,
                            HexError::RateLimitCooldown { .. }
                                | HexError::DailyBudgetExceeded { .. }
                        ) =>
                {
                    return Err(err);
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        Err(HexError::NotFound(format!(
            "snap_ids not found in chat history for mid={mid}"
        )))
    }

    /// Receive chat files into `target_dir_id` (`POST /api/1.0/web/26.0/chat_history/receive_files`).
    pub async fn receive_chat_files(
        &self,
        target: &Driver115,
        contact_id: &str,
        mid: &str,
        snap_ids: &[String],
        target_dir_id: &str,
    ) -> Result<()> {
        self.receive_chat_files_part(target, contact_id, mid, snap_ids, target_dir_id, None)
            .await
    }

    /// Receive chat files with optional partial file/folder filters (`part_file_ids`/`part_folder_ids`).
    pub async fn receive_chat_files_part(
        &self,
        target: &Driver115,
        contact_id: &str,
        mid: &str,
        snap_ids: &[String],
        target_dir_id: &str,
        parts: Option<&ChatReceiveParts>,
    ) -> Result<()> {
        let contact = normalize_chat_contact_id(contact_id);
        let mid = mid.trim();
        let target_dir = target_dir_id.trim();
        if contact.is_empty() || mid.is_empty() || snap_ids.is_empty() || target_dir.is_empty() {
            return Err(HexError::InvalidInput(
                "incomplete chat receive parameters".into(),
            ));
        }

        let mut form = vec![
            ("contact_id".to_owned(), contact),
            ("mid".to_owned(), mid.to_owned()),
            ("snap_ids".to_owned(), snap_ids.join(",")),
            ("target".to_owned(), format!("U_1_{target_dir}")),
        ];
        if let Some(p) = parts {
            if let Some(ref fids) = p.file_ids {
                let raw = serde_json::to_string(fids)
                    .map_err(|e| HexError::Serialization(format!("part_file_ids: {e}")))?;
                form.push(("part_file_ids".to_owned(), raw));
            }
            if let Some(ref dids) = p.folder_ids {
                let raw = serde_json::to_string(dids)
                    .map_err(|e| HexError::Serialization(format!("part_folder_ids: {e}")))?;
                form.push(("part_folder_ids".to_owned(), raw));
            }
        }

        let parsed = self
            .chat_request(
                target,
                Method::POST,
                &self.endpoint(CHAT_RECEIVE_PATH),
                Some(&form),
            )
            .await?;
        if !chat_response_ok(&parsed) {
            return Err(HexError::Upstream {
                code: 0,
                message: format!("chat receive failed: {}", compact_json(&parsed)),
            });
        }
        Ok(())
    }

    async fn chat_history(
        &self,
        driver: &Driver115,
        contact_id: &str,
        limit: usize,
    ) -> Result<Value> {
        let contacts = serde_json::json!({ contact_id: [0, 0] }).to_string();
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("contacts", &contacts)
            .append_pair("limit", &limit.to_string())
            .append_pair("order", "0")
            .append_pair("include", "1")
            .finish();
        let url = format!("{}?{query}", self.endpoint(CHAT_HISTORY_PATH));
        self.chat_request(driver, Method::GET, &url, None).await
    }

    async fn chat_request(
        &self,
        driver: &Driver115,
        method: Method,
        url: &str,
        form: Option<&[(String, String)]>,
    ) -> Result<Value> {
        // Respect Wave 5 per-UID rate limiter and daily budget before sending.
        driver.pace_and_charge_background().await?;

        let cred = driver.client().credential().ok_or_else(|| {
            HexError::Auth("chat transfer requires valid 115 cookie credential".into())
        })?;
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&cred.to_cookie_header())
                .map_err(|e| HexError::Auth(format!("invalid cookie header: {e}")))?,
        );
        headers.insert(USER_AGENT, HeaderValue::from_static(CHAT_UA));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(ORIGIN, HeaderValue::from_static("https://115.com"));
        headers.insert(REFERER, HeaderValue::from_static("https://115.com/chat"));

        let mut req = driver
            .client()
            .http_client()
            .request(method.clone(), url)
            .headers(headers);
        if let Some(pairs) = form
            && method != Method::GET
        {
            let encoded = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .finish();
            req = req
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(encoded);
        }

        let started = Instant::now();
        let method_str = method.as_str().to_owned();
        let account = driver.account_name().to_owned();
        let record_trace = |status: u16, ok: bool, detail: String| {
            if is_debug_115_enabled() {
                record_debug_115_event(Debug115Event::new(
                    "chat",
                    account.as_str(),
                    method_str.as_str(),
                    url,
                    status,
                    started.elapsed().as_millis() as u64,
                    ok,
                    detail,
                ));
            }
        };

        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                record_trace(0, false, e.to_string());
                return Err(HexError::Network(format!("115 chat request failed: {e}")));
            }
        };
        let status = resp.status().as_u16();
        let raw = match resp.bytes().await {
            Ok(raw) => raw,
            Err(e) => {
                record_trace(status, false, format!("read body failed: {e}"));
                return Err(HexError::Network(format!("115 chat read body failed: {e}")));
            }
        };

        // Run unified WAF / 405 / 429 / HTML block detection and per-account cooldown tracking.
        if let Err(err) = driver.handle_upstream_error_pub(
            driver
                .client()
                .check_raw_http_status_for_client(status, &raw),
        ) {
            record_trace(status, false, err.to_string());
            return Err(err);
        }

        let parsed: Value = match serde_json::from_slice(&raw) {
            Ok(val) => val,
            Err(_) => {
                let preview = String::from_utf8_lossy(&raw[..raw.len().min(160)]).into_owned();
                record_trace(status, false, format!("non-JSON response: {preview}"));
                return Err(HexError::Serialization(format!(
                    "115 chat returned non-JSON: {preview}"
                )));
            }
        };

        if parsed.get("state").and_then(Value::as_bool) == Some(false) {
            let summary = compact_json(&parsed);
            record_trace(status, false, summary.clone());
            if chat_send_limit_reached(&parsed) {
                return Err(HexError::Upstream {
                    code: CHAT_SEND_LIMIT_CODE,
                    message: format!("115 chat send daily limit reached: {summary}"),
                });
            }
            let code = parsed
                .get("code")
                .or_else(|| parsed.get("errno"))
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0);
            if is_deterministic_cookie_failure_code(code) {
                driver
                    .client()
                    .notify_cookie_failure(&format!("115 chat login invalid (code={code})"));
                let err = HexError::Auth(format!("115 chat auth failed ({code})"));
                return driver.handle_upstream_error_pub(Err(err));
            }
            return Err(HexError::Upstream {
                code,
                message: format!("115 chat api failed: {summary}"),
            });
        }

        record_trace(status, true, format!("bytes={}", raw.len()));
        Ok(parsed)
    }
}

async fn resolve_driver_user_id(driver: &Driver115) -> Result<String> {
    if let Some(uid) = driver
        .client()
        .credential()
        .and_then(|c| c.numeric_user_id())
        && uid > 0
    {
        return Ok(uid.to_string());
    }
    driver.pace_and_charge_background().await?;
    let uid = driver.handle_upstream_error_pub(driver.client().ensure_user_id().await)?;
    if uid <= 0 {
        return Err(HexError::Auth(format!(
            "115 account {} missing numeric user ID",
            driver.account_name()
        )));
    }
    Ok(uid.to_string())
}

fn emit_progress<F>(cb: &mut Option<F>, progress: ChatTransferProgress)
where
    F: FnMut(ChatTransferProgress),
{
    if let Some(f) = cb.as_mut() {
        f(progress);
    }
}

fn chat_file_entry(file: &VfsFile) -> Value {
    let is_dir = file.is_dir;
    let ext = Path::new(&file.name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let typ = if is_dir {
        "folder".to_owned()
    } else if ext.is_empty() {
        "file".to_owned()
    } else {
        ext
    };
    let size = if is_dir { 0 } else { file.size };
    let sha1 = if is_dir { "" } else { file.sha1.as_str() };
    let folder = if is_dir { 1 } else { 0 };
    serde_json::json!({
        "pickcode": file.pick_code,
        "pid": file.parent_id,
        "t": typ,
        "n": file.name,
        "s": size,
        "folder": folder,
        "sha1": sha1,
        "video": -1,
    })
}

fn chat_history_items<'a>(resp: &'a Value, contact_id: &str) -> Vec<&'a Value> {
    resp.get("data")
        .and_then(|d| d.get(contact_id))
        .and_then(|c| c.get("list"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().collect())
        .unwrap_or_default()
}

fn pick_chat_items(obj: &Value) -> Vec<&Value> {
    match obj {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(map) => {
            for key in ["messages", "list", "records", "items", "data"] {
                if let Some(child) = map.get(key) {
                    let rows = pick_chat_items(child);
                    if !rows.is_empty() {
                        return rows;
                    }
                }
            }
            for child in map.values() {
                let rows = pick_chat_items(child);
                if !rows.is_empty() {
                    return rows;
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn snap_ids_for_mid(resp: &Value, contact_id: &str, mid: &str) -> Vec<String> {
    let mut items = chat_history_items(resp, contact_id);
    if items.is_empty() {
        items = pick_chat_items(resp);
    }
    for item in items {
        if first_deep_string(item, &["mid", "message_id", "msg_id", "id"]).as_deref() == Some(mid) {
            return collect_deep_strings(item, &["snap_id", "snapId", "snapid", "snap_ids"]);
        }
    }
    Vec::new()
}

fn first_deep_string(obj: &Value, keys: &[&str]) -> Option<String> {
    collect_deep_strings(obj, keys).into_iter().next()
}

fn collect_deep_strings(obj: &Value, keys: &[&str]) -> Vec<String> {
    let wanted: HashSet<&str> = keys.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    walk_deep(obj, &wanted, &mut seen, &mut out);
    out
}

fn walk_deep(
    value: &Value,
    wanted: &HashSet<&str>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    match value {
        Value::Object(map) => {
            for (k, child) in map {
                if wanted.contains(k.as_str()) {
                    for part in split_chat_value(child) {
                        if seen.insert(part.clone()) {
                            out.push(part);
                        }
                    }
                }
                walk_deep(child, wanted, seen, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_deep(child, wanted, seen, out);
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(decoded) = serde_json::from_str::<Value>(trimmed)
            {
                walk_deep(&decoded, wanted, seen, out);
            }
        }
        _ => {}
    }
}

fn split_chat_value(value: &Value) -> Vec<String> {
    match value {
        Value::Array(arr) => arr.iter().flat_map(split_chat_value).collect(),
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Value::Number(n) => vec![n.to_string()],
        _ => Vec::new(),
    }
}

fn chat_response_ok(resp: &Value) -> bool {
    if resp.get("state").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    match resp.get("code") {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) == 0,
        Some(Value::String(s)) => s.trim().is_empty() || s.trim() == "0",
        _ => false,
    }
}

fn chat_send_limit_reached(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if let Some(c) = map.get("code") {
                let is_limit = c.as_i64() == Some(CHAT_SEND_LIMIT_CODE)
                    || c.as_str().is_some_and(|s| s.trim() == "43400012");
                if is_limit {
                    return true;
                }
            }
            if let Some(msg) = map.get("message").and_then(Value::as_str)
                && (msg.contains("次数已达上限") || msg.contains("明天再试"))
            {
                return true;
            }
            map.values().any(chat_send_limit_reached)
        }
        Value::Array(arr) => arr.iter().any(chat_send_limit_reached),
        _ => false,
    }
}

fn compact_json(value: &Value) -> String {
    let raw = value.to_string();
    if raw.len() > 500 {
        raw[..500].to_owned()
    } else {
        raw
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::{get, post};
    use hexgate_core::budget::AccountBudgetRegistry;
    use parking_lot::Mutex;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;

    fn mk_file(idx: usize, is_dir: bool) -> VfsFile {
        VfsFile {
            id: format!("id_{idx}"),
            parent_id: "0".into(),
            name: if is_dir {
                format!("Folder_{idx}")
            } else {
                format!("Movie_{idx}.mkv")
            },
            size: if is_dir { 0 } else { 1024 * (idx as i64 + 1) },
            is_dir,
            pick_code: format!("pc_{idx}"),
            sha1: if is_dir {
                String::new()
            } else {
                format!("{idx:040X}")
            },
            ..Default::default()
        }
    }

    #[test]
    fn splits_batches_respecting_115_nodes_and_50_folders_limits() {
        let mut items: Vec<VfsFile> = (0..130).map(|i| mk_file(i, false)).collect();
        let batches = split_chat_batch_entries(&items);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), 115);
        assert_eq!(batches[1].len(), 15);

        items = (0..75).map(|i| mk_file(i, true)).collect();
        let dir_batches = split_chat_batch_entries(&items);
        assert_eq!(dir_batches.len(), 2);
        assert_eq!(dir_batches[0].len(), 50);
        assert_eq!(dir_batches[1].len(), 25);
    }

    #[tokio::test]
    async fn chat_transfer_full_flow_history_poll_dedupe_cancel_and_limit() {
        let send_calls = Arc::new(AtomicUsize::new(0));
        let receive_calls = Arc::new(AtomicUsize::new(0));
        let history_calls = Arc::new(AtomicUsize::new(0));
        let received_payloads = Arc::new(Mutex::new(Vec::<String>::new()));
        let fail_limit = Arc::new(AtomicBool::new(false));

        let sc = send_calls.clone();
        let rc = receive_calls.clone();
        let hc = history_calls.clone();
        let rp = received_payloads.clone();
        let fl = fail_limit.clone();

        let app = Router::new()
            .route(
                CHAT_SEND_PATH,
                post(move |_body: String| {
                    let sc = sc.clone();
                    let fl = fl.clone();
                    async move {
                        if fl.load(Ordering::SeqCst) {
                            return r#"{"state":false,"code":43400012,"message":"今日发送次数已达上限，请明天再试"}"#.to_owned();
                        }
                        let n = sc.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            // First batch returns mid WITHOUT snap_ids -> forces chat_history/ls poll!
                            r#"{"state":true,"data":{"mid":"mid_1"}}"#.to_owned()
                        } else {
                            // Second batch includes inline snap_id directly
                            format!(r#"{{"state":true,"data":{{"mid":"mid_{n}","snap_id":"snap_{n}"}}}}"#)
                        }
                    }
                }),
            )
            .route(
                CHAT_HISTORY_PATH,
                get(move || {
                    let hc = hc.clone();
                    async move {
                        let attempt = hc.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            // Not visible yet on 1st attempt -> exercises retry!
                            return r#"{"state":true,"data":{"1001":{"list":[]}}}"#;
                        }
                        r#"{"state":true,"data":{"1001":{"list":[{"mid":"mid_1","content":"{\"snap_id\":\"snap_from_hist\"}"}]}}}"#
                    }
                }),
            )
            .route(
                CHAT_RECEIVE_PATH,
                post(move |body: String| {
                    let rc = rc.clone();
                    let rp = rp.clone();
                    async move {
                        rc.fetch_add(1, Ordering::SeqCst);
                        rp.lock().push(body);
                        r#"{"state":true,"code":0}"#
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let budgets = AccountBudgetRegistry::new();
        let src = Arc::new(
            Driver115::new(
                "src-main",
                "UID=1001_A1_1; CID=c1; SEID=s1",
                None,
                budgets.clone(),
                100.0,
                100.0,
                0,
            )
            .unwrap(),
        );
        let dst = Arc::new(
            Driver115::new(
                "dst-guest",
                "UID=2002_A1_1; CID=c2; SEID=s2",
                None,
                budgets,
                100.0,
                100.0,
                0,
            )
            .unwrap(),
        );

        let client = ChatTransferClient::new()
            .with_base_url(format!("http://{addr}"))
            .with_history_poll_delay(Duration::ZERO);

        // Build 117 files: 1 already exists with matching SHA1, leaving 116 -> 2 batches (115 + 1)
        let files: Vec<VfsFile> = (0..117).map(|i| mk_file(i, false)).collect();
        let existing = vec![mk_file(0, false)];
        let mut req = ChatTransferRequest::new(src.clone(), dst.clone(), files, "999");
        req.existing_target_files = Some(existing);

        let phases = Arc::new(Mutex::new(Vec::<String>::new()));
        let ph = phases.clone();
        let res = client
            .transfer_with_callbacks(
                &req,
                None,
                Some(move |p: ChatTransferProgress| {
                    ph.lock().push(p.phase);
                }),
            )
            .await
            .unwrap();

        assert_eq!(res.existed, 1);
        assert_eq!(res.transferred, 116);
        assert_eq!(res.batches_sent, 2);
        assert_eq!(res.mids, vec!["mid_1", "mid_2"]);
        assert!(!res.cancelled);
        assert_eq!(history_calls.load(Ordering::SeqCst), 2);
        assert_eq!(receive_calls.load(Ordering::SeqCst), 2);
        assert!(received_payloads.lock()[0].contains("snap_ids=snap_from_hist"));
        assert!(received_payloads.lock()[0].contains("target=U_1_999"));
        assert!(phases.lock().iter().any(|p| p == "completed"));

        // Cooperative cancellation before start
        let cancel_tok = ChatCancelToken::new();
        cancel_tok.cancel();
        let cancel_res = client
            .transfer_with_callbacks(&req, Some(&cancel_tok), None::<fn(ChatTransferProgress)>)
            .await
            .unwrap();
        assert!(cancel_res.cancelled);
        assert_eq!(cancel_res.transferred, 0);

        // Daily send limit detection (43400012)
        fail_limit.store(true, Ordering::SeqCst);
        let mut limit_req = ChatTransferRequest::new(src, dst, vec![mk_file(500, false)], "999");
        limit_req.existing_target_files = Some(Vec::new());
        let err = client.transfer(&limit_req).await.unwrap_err();
        assert!(is_chat_send_limit_error(&err));
    }
}
