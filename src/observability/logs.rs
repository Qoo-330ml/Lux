use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt, fs,
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
};

use serde_json::Value;
use time::{Date, Month, OffsetDateTime, format_description::well_known::Rfc3339};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

pub const LOG_DIRECTORY: &str = "logs";
pub const LOG_ARCHIVE_DIRECTORY: &str = "archive";
pub const EMBY_VIRTUAL_SERVER_LOG_NAME: &str = "embyserver.txt";
pub const MAX_LOG_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_LOG_LINES_LIMIT: usize = 1000;
pub const MAX_EXPORT_DAYS: i64 = 31;
pub const LOG_SEGMENT_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_LOG_ARCHIVES: usize = 20;
const DEFAULT_EXPORT_DAYS: i64 = 7;
const MAX_DAILY_LOG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXPORT_BYTES: u64 = 128 * 1024 * 1024;
/// Byte budget for the polled activity list.
///
/// The admin dashboard asks for this list every 15 seconds, so the read must stay cheap even when
/// the retained log volume is large. Daily files and archive members are read from their newest end
/// first (see `read_daily_log_file` and `read_archive_member`), and the read gives up once the
/// budget is spent. Two honest consequences, both accepted for the polling path: the list can come
/// back shorter than the login/playback quotas when the newest bytes carry too few activity records,
/// and the truncation flag returned by `scan_log_records` is not reported to anyone.
///
/// Admin pages that must not silently miss older records use `MAX_RETAINED_SCAN_BYTES` instead.
const MAX_EVENT_SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Byte ceiling for the admin pages that must not silently miss older records: the audit list and
/// one job's event list.
///
/// Both are opened on demand instead of being polled, so they may cover the whole retained volume.
/// The ceiling is derived from the retention constants rather than hand-picked so a large
/// installation cannot lose older records from those pages. The audit list stops early once a page
/// is complete and no older day can outrank it, so its common case only touches the newest segments.
/// The job-event list never stops early because its response carries an exact `total`: even its
/// first page reads the whole retained volume (up to this ceiling). Reads snapshot and open their
/// bounded file handles under a brief lock, then release the log manager mutex before streaming
/// disk/ZIP data so writers never stall behind a large scan. Both reads are streamed with the byte
/// prefilter and a page-sized buffer, so memory stays bounded even when the disk read grows with
/// the retained volume.
///
/// The job-event `total` is exact within the steady-state retention (at most `MAX_LOG_ARCHIVES`
/// archives plus the daily files). Log migration defers archive pruning
/// (`storage::database_cleanup`), which can leave one extra archive per migrated day; while that
/// happens the source count can exceed `MAX_EVENT_SCAN_FILES`, so `total` becomes a lower bound and
/// the oldest events are unreachable. That window is transient and accepted.
const MAX_RETAINED_SCAN_BYTES: u64 = LOG_SEGMENT_BYTES.saturating_mul(MAX_LOG_ARCHIVES as u64 + 2);
/// Hard ceiling on the number of log files one page request may open: the retention keeps at most
/// `MAX_LOG_ARCHIVES` archived segments plus the daily files still being written. Migration batches
/// can leave one daily file per migrated day, and deferred pruning can leave extra archives, which
/// is why a lower bound on `total` is possible (see `MAX_RETAINED_SCAN_BYTES`).
const MAX_EVENT_SCAN_FILES: usize = MAX_LOG_ARCHIVES + 8;
/// Deep pages are refused instead of materialised.
///
/// The admin console only requests the first page with at most 100 rows per page, so this still
/// admits roughly the first hundred pages of the audit log while keeping one request from buffering
/// the whole log (and holding the log mutex) for an arbitrarily large `offset`.
const MAX_LOG_PAGE_WINDOW: usize = 10_000;
/// A single JSONL record larger than this is skipped instead of being buffered in memory.
const MAX_EVENT_LINE_BYTES: usize = 1024 * 1024;

const _: () = assert!(
    MAX_RETAINED_SCAN_BYTES >= LOG_SEGMENT_BYTES.saturating_mul(MAX_LOG_ARCHIVES as u64 + 1)
);
const _: () = assert!(MAX_EVENT_SCAN_FILES > MAX_LOG_ARCHIVES);

const ACTIVITY_EVENT_TYPES: [&str; 4] = [
    "AUTH_LOGIN",
    "PLAYBACK_STARTED",
    "PLAYBACK_PAUSED",
    "PLAYBACK_STOPPED",
];

type SharedLogManager = Arc<StdMutex<Option<LogManager>>>;
type LogManagerRegistry = StdMutex<HashMap<PathBuf, Weak<StdMutex<Option<LogManager>>>>>;
static LOG_MANAGER_REGISTRY: OnceLock<LogManagerRegistry> = OnceLock::new();

/// Cloneable handle for structured JSONL logging and application event records.
#[derive(Clone)]
pub struct LogStore {
    config_dir: PathBuf,
    manager: SharedLogManager,
}

#[derive(Debug)]
pub struct ScanJobLogEvent {
    pub id: String,
    pub job_id: String,
    pub level: String,
    pub event_code: String,
    pub message: String,
    pub details_json: String,
    pub created_at: i64,
}

#[derive(Debug)]
pub struct AuditLogEvent {
    pub id: String,
    pub actor_user_id: Option<String>,
    pub actor_username: Option<String>,
    pub event_type: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub metadata_json: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogFileSummary {
    pub name: String,
    pub date_created: String,
    pub date_modified: String,
    pub size: u64,
}

pub fn is_valid_daily_log_query_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains("..")
    {
        return false;
    }
    trimmed.eq_ignore_ascii_case(EMBY_VIRTUAL_SERVER_LOG_NAME)
        || parse_daily_log_name(trimmed).is_some()
}

pub(crate) struct NewAuditLogEvent<'a> {
    pub(crate) id: &'a str,
    pub(crate) actor_user_id: Option<&'a str>,
    pub(crate) actor_username: Option<&'a str>,
    pub(crate) event_type: &'a str,
    pub(crate) target_type: Option<&'a str>,
    pub(crate) target_id: Option<&'a str>,
    pub(crate) metadata_json: &'a str,
}

/// Opens the manager on first use inside an already-blocking context.
fn open_manager<'a>(
    slot: &'a mut Option<LogManager>,
    config_dir: &Path,
) -> io::Result<&'a mut LogManager> {
    if slot.is_none() {
        *slot = Some(LogManager::open(config_dir)?);
    }
    slot.as_mut()
        .ok_or_else(|| io::Error::other("日志 writer 尚未初始化"))
}

impl LogStore {
    pub fn new(config_dir: &Path) -> Self {
        let manager_key = config_dir.to_path_buf();
        let registry = LOG_MANAGER_REGISTRY.get_or_init(Default::default);
        let mut registry = match registry.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        registry.retain(|_, manager| manager.strong_count() > 0);
        let manager = registry
            .get(&manager_key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let manager = Arc::new(StdMutex::new(None));
                registry.insert(manager_key.clone(), Arc::downgrade(&manager));
                manager
            });
        Self {
            config_dir: manager_key,
            manager,
        }
    }

    #[cfg(test)]
    fn new_with_limits_for_test(
        config_dir: &Path,
        active_date: Date,
        segment_limit: u64,
        archive_limit: usize,
    ) -> io::Result<Self> {
        let store = Self::new(config_dir);
        let manager =
            LogManager::open_with_limits(config_dir, active_date, segment_limit, archive_limit)?;
        let mut slot = store
            .manager
            .lock()
            .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
        *slot = Some(manager);
        drop(slot);
        Ok(store)
    }

    pub async fn open(config_dir: &Path) -> io::Result<Self> {
        let store = Self::new(config_dir);
        store.initialize().await?;
        Ok(store)
    }

    async fn initialize(&self) -> io::Result<()> {
        let manager = Arc::clone(&self.manager);
        let config_dir = self.config_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut manager = manager
                .lock()
                .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
            if manager.is_none() {
                *manager = Some(LogManager::open(&config_dir)?);
            }
            Ok(())
        })
        .await
        .map_err(|error| io::Error::other(format!("日志 writer 初始化任务失败: {error}")))?
    }

    pub async fn append_json(&self, record: Value) -> io::Result<()> {
        // Redact here, not only at the call sites: any caller that writes a record must not be
        // able to persist a token or cookie by forgetting the helper.
        let record = redact_sensitive_log_values(record);
        let manager = Arc::clone(&self.manager);
        let config_dir = self.config_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut line = serde_json::to_vec(&record)
                .map_err(|error| io::Error::other(format!("日志记录编码失败: {error}")))?;
            line.push(b'\n');
            let mut slot = manager
                .lock()
                .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
            // Open on first use inside this blocking task: a separate initialize() would cost a
            // second thread hop per record.
            open_manager(&mut slot, &config_dir)?.write_line(&line)
        })
        .await
        .map_err(|error| io::Error::other(format!("日志写入任务失败: {error}")))?
    }

    pub(crate) async fn append_json_batch_and_sync(&self, records: Vec<Value>) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let records = records
            .into_iter()
            .map(redact_sensitive_log_values)
            .collect::<Vec<_>>();
        let manager = Arc::clone(&self.manager);
        let config_dir = self.config_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut slot = manager
                .lock()
                .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
            let manager = open_manager(&mut slot, &config_dir)?;
            manager.defer_archive_pruning = true;
            for record in records {
                let mut line = serde_json::to_vec(&record)
                    .map_err(|error| io::Error::other(format!("日志记录编码失败: {error}")))?;
                line.push(b'\n');
                let record_date = record["timestamp"]
                    .as_str()
                    .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
                    .or_else(|| {
                        record["createdAt"]
                            .as_i64()
                            .and_then(|value| OffsetDateTime::from_unix_timestamp(value).ok())
                    })
                    .map(|value| value.date())
                    .unwrap_or_else(|| OffsetDateTime::now_utc().date());
                manager.write_line_for_date(record_date, &line)?;
            }
            if let Some(file) = manager.active_file.as_mut() {
                file.flush()?;
                file.sync_all()?;
            }
            Ok(())
        })
        .await
        .map_err(|error| io::Error::other(format!("日志批量写入任务失败: {error}")))?
    }

    pub(crate) async fn suspend_archive_pruning(&self) -> io::Result<()> {
        self.initialize().await?;
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let mut manager = manager
                .lock()
                .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
            let manager = manager
                .as_mut()
                .ok_or_else(|| io::Error::other("日志 writer 尚未初始化"))?;
            manager.defer_archive_pruning = true;
            Ok(())
        })
        .await
        .map_err(|error| io::Error::other(format!("日志归档延期清理任务失败: {error}")))?
    }

    pub(crate) async fn prune_archives(&self) -> io::Result<()> {
        self.initialize().await?;
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let mut manager = manager
                .lock()
                .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
            let manager = manager
                .as_mut()
                .ok_or_else(|| io::Error::other("日志 writer 尚未初始化"))?;
            let previous_pruning_state = manager.defer_archive_pruning;
            manager.defer_archive_pruning = false;
            let result = manager.prune_archives();
            if result.is_err() {
                manager.defer_archive_pruning = previous_pruning_state;
            }
            result
        })
        .await
        .map_err(|error| io::Error::other(format!("日志归档清理任务失败: {error}")))?
    }

    pub(crate) async fn existing_scan_job_event_ids(
        &self,
        expected_ids: &[String],
    ) -> io::Result<HashSet<String>> {
        self.existing_record_ids("scan_job_event", expected_ids)
            .await
    }

    pub(crate) async fn existing_audit_event_ids(
        &self,
        expected_ids: &[String],
    ) -> io::Result<HashSet<String>> {
        self.existing_record_ids("admin_audit_event", expected_ids)
            .await
    }

    async fn existing_record_ids(
        &self,
        record_type: &'static str,
        expected_ids: &[String],
    ) -> io::Result<HashSet<String>> {
        if expected_ids.is_empty() {
            return Ok(HashSet::new());
        }
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let archive_dir = archive_dir(&self.config_dir);
        let expected_ids = expected_ids.iter().cloned().collect::<HashSet<_>>();
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let _manager = manager
                .lock()
                .map_err(|_| io::Error::other("日志 writer 状态不可用"))?;
            read_record_ids(&log_dir, &archive_dir, record_type, &expected_ids)
        })
        .await
        .map_err(|error| io::Error::other(format!("任务日志索引读取失败: {error}")))?
    }

    pub(crate) async fn verify_scan_job_event_ids(
        &self,
        expected_ids: &[String],
    ) -> io::Result<()> {
        let persisted_ids = self.existing_scan_job_event_ids(expected_ids).await?;
        verify_expected_log_ids(expected_ids, &persisted_ids, "任务日志")
    }

    pub(crate) async fn verify_audit_event_ids(&self, expected_ids: &[String]) -> io::Result<()> {
        let persisted_ids = self.existing_audit_event_ids(expected_ids).await?;
        verify_expected_log_ids(expected_ids, &persisted_ids, "审计日志")
    }

    pub async fn append_scan_job_event(
        &self,
        id: &str,
        job_id: &str,
        level: &str,
        event_code: &str,
        message: &str,
        details_json: &str,
    ) -> io::Result<()> {
        if !matches!(level, "INFO" | "WARN" | "ERROR") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "任务事件级别无效",
            ));
        }
        let details = serde_json::from_str::<Value>(details_json)
            .map(redact_sensitive_log_values)
            .unwrap_or_else(|_| serde_json::json!({ "invalid": true }));
        let message = redact_sensitive_log_values(Value::String(message.to_owned()))
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let created_at = OffsetDateTime::now_utc();
        self.append_json(serde_json::json!({
            "recordType": "scan_job_event",
            "id": id,
            "jobId": job_id,
            "level": level,
            "eventCode": event_code,
            "message": message,
            "details": details,
            "timestamp": created_at
                .format(&Rfc3339)
                .unwrap_or_else(|_| created_at.unix_timestamp().to_string()),
            "createdAt": created_at.unix_timestamp(),
        }))
        .await
    }

    pub async fn list_scan_job_events(
        &self,
        job_id: &str,
        level: Option<&str>,
        event_code: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> io::Result<(i64, Vec<ScanJobLogEvent>)> {
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let archive_dir = archive_dir(&self.config_dir);
        let job_id = job_id.to_owned();
        let level = level.map(str::to_owned);
        let event_code = event_code.map(str::to_owned);
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let sources = snapshot_log_sources(&manager, &log_dir, &archive_dir)?;
            read_scan_job_events_from_sources(
                sources,
                &job_id,
                level.as_deref(),
                event_code.as_deref(),
                offset,
                limit,
            )
        })
        .await
        .map_err(|error| io::Error::other(format!("任务日志读取任务失败: {error}")))?
    }

    pub(crate) async fn append_audit_event(&self, event: NewAuditLogEvent<'_>) -> io::Result<()> {
        let metadata = serde_json::from_str::<Value>(event.metadata_json)
            .map(redact_sensitive_log_values)
            .unwrap_or_else(|_| serde_json::json!({ "invalid": true }));
        let created_at = OffsetDateTime::now_utc();
        self.append_json(serde_json::json!({
            "recordType": "admin_audit_event",
            "id": event.id,
            "actorUserId": event.actor_user_id,
            "actorUsername": event.actor_username,
            "eventType": event.event_type,
            "targetType": event.target_type,
            "targetId": event.target_id,
            "metadata": metadata,
            "timestamp": created_at
                .format(&Rfc3339)
                .unwrap_or_else(|_| created_at.unix_timestamp().to_string()),
            "createdAt": created_at.unix_timestamp(),
        }))
        .await
    }

    pub async fn list_audit_events(
        &self,
        offset: i64,
        limit: i64,
    ) -> io::Result<(i64, Vec<AuditLogEvent>)> {
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let archive_dir = archive_dir(&self.config_dir);
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let sources = snapshot_log_sources(&manager, &log_dir, &archive_dir)?;
            read_audit_events_from_sources(sources, offset, limit, None)
        })
        .await
        .map_err(|error| io::Error::other(format!("审计日志读取任务失败: {error}")))?
    }

    pub async fn list_audit_events_filtered(
        &self,
        offset: i64,
        limit: i64,
        min_created_at: Option<i64>,
        has_user_id: Option<bool>,
    ) -> io::Result<(i64, Vec<AuditLogEvent>)> {
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let archive_dir = archive_dir(&self.config_dir);
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let sources = snapshot_log_sources(&manager, &log_dir, &archive_dir)?;
            reader::read_audit_events_filtered_from_sources(
                sources,
                offset,
                limit,
                min_created_at,
                has_user_id,
            )
        })
        .await
        .map_err(|error| io::Error::other(format!("审计日志读取任务失败: {error}")))?
    }

    pub async fn list_daily_log_files(&self) -> io::Result<Vec<LogFileSummary>> {
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            reader::list_daily_log_files_blocking(&manager, &log_dir)
        })
        .await
        .map_err(|error| io::Error::other(format!("日志文件列表读取失败: {error}")))?
    }

    pub async fn read_daily_log_text(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> io::Result<Option<String>> {
        if !is_valid_daily_log_query_name(name) {
            return Ok(None);
        }
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let manager = Arc::clone(&self.manager);
        let name = name.trim().to_owned();
        let max_bytes = max_bytes.clamp(1, MAX_LOG_TEXT_BYTES);
        tokio::task::spawn_blocking(move || {
            reader::read_daily_log_text_blocking(&manager, &log_dir, &name, max_bytes)
        })
        .await
        .map_err(|error| io::Error::other(format!("日志文件读取失败: {error}")))?
    }

    pub async fn read_daily_log_lines(
        &self,
        name: &str,
        offset: usize,
        limit: usize,
    ) -> io::Result<Option<(usize, Vec<String>)>> {
        if !is_valid_daily_log_query_name(name) {
            return Ok(None);
        }
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let manager = Arc::clone(&self.manager);
        let name = name.trim().to_owned();
        let limit = limit.clamp(1, MAX_LOG_LINES_LIMIT);
        tokio::task::spawn_blocking(move || {
            reader::read_daily_log_lines_blocking(&manager, &log_dir, &name, offset, limit)
        })
        .await
        .map_err(|error| io::Error::other(format!("日志行读取失败: {error}")))?
    }

    pub async fn list_activity_events(&self, limit: i64) -> io::Result<Vec<AuditLogEvent>> {
        self.initialize().await?;
        let log_dir = log_dir(&self.config_dir);
        let archive_dir = archive_dir(&self.config_dir);
        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            let sources = snapshot_log_sources(&manager, &log_dir, &archive_dir)?;
            read_activity_events_from_sources(sources, limit)
        })
        .await
        .map_err(|error| io::Error::other(format!("近期活动日志读取任务失败: {error}")))?
    }

    pub(crate) fn writer(&self) -> LogWriter {
        LogWriter {
            manager: Arc::clone(&self.manager),
        }
    }
}

/// Placeholder that replaces a whole sensitive key or value.
pub(crate) const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Placeholder that replaces a whole string value carrying a URL.
pub(crate) const REDACTED_URL_PLACEHOLDER: &str = "[REDACTED_URL]";

/// Fragments a JSON key's normalized name (letters and digits only, lowercased) may contain for
/// [`redact_sensitive_log_values`] to replace the whole value stored under that key.
///
/// This table, [`SENSITIVE_KEY_SUFFIXES`], [`SENSITIVE_VALUE_MARKERS`] and
/// [`SENSITIVE_URL_MARKERS`] are the single source of the redaction rules:
/// `redacting_writer::may_need_redaction` derives its fast pre-check from them. A rule added to
/// these tables therefore cannot bypass the pre-check and silently stop redacting `tracing`
/// output. Add rules here instead of writing literals inside the redactor.
pub(crate) const SENSITIVE_KEY_FRAGMENTS: [&str; 7] = [
    "password",
    "token",
    "secret",
    "cookie",
    "authorization",
    "apikey",
    "credential",
];

/// Normalized key suffixes that make the whole value sensitive regardless of the key's prefix.
pub(crate) const SENSITIVE_KEY_SUFFIXES: [&str; 2] = ["url", "uri"];

/// Markers that make a whole string value sensitive when they appear anywhere in its lowercased
/// form.
pub(crate) const SENSITIVE_VALUE_MARKERS: [&str; 8] = [
    "token=",
    "api_key=",
    "apikey=",
    "secret=",
    "password=",
    "cookie=",
    "authorization:",
    "bearer ",
];

/// Markers that make a whole string value a URL when they appear anywhere in its lowercased form.
pub(crate) const SENSITIVE_URL_MARKERS: [&str; 2] = ["http://", "https://"];

/// Replaces every sensitive key or value in `value`, recursing into nested objects and arrays.
///
/// The rules come from the `SENSITIVE_*` tables above and nowhere else, and every string
/// comparison is case-insensitive: keys are normalized to letters and digits, value markers are
/// matched against the lowercased string, and the URL markers likewise, so `HTTPS://EXAMPLE.COM/x`
/// is replaced by [`REDACTED_URL_PLACEHOLDER`] just like its lowercase form.
pub(crate) fn redact_sensitive_log_values(mut value: Value) -> Value {
    match &mut value {
        Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                if key_name_is_sensitive(key) {
                    *value = Value::String(REDACTED_PLACEHOLDER.to_owned());
                } else {
                    *value = redact_sensitive_log_values(value.clone());
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                *value = redact_sensitive_log_values(value.clone());
            }
        }
        Value::String(value) => {
            let normalized = value.to_ascii_lowercase();
            if SENSITIVE_URL_MARKERS
                .iter()
                .any(|marker| normalized.contains(marker))
            {
                *value = REDACTED_URL_PLACEHOLDER.to_owned();
            } else if SENSITIVE_VALUE_MARKERS
                .iter()
                .any(|marker| normalized.contains(marker))
            {
                *value = REDACTED_PLACEHOLDER.to_owned();
            }
        }
        _ => {}
    }
    value
}

/// Whether the whole value stored under `key` is replaced.
fn key_name_is_sensitive(key: &str) -> bool {
    let normalized_key = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    SENSITIVE_KEY_FRAGMENTS
        .iter()
        .any(|fragment| normalized_key.contains(fragment))
        || SENSITIVE_KEY_SUFFIXES
            .iter()
            .any(|suffix| normalized_key.ends_with(suffix))
}

// ---------------------------------------------------------------------------------------------
// Bounded event reads
//
// The page readers below must do work proportional to the requested page instead of the retained
// log volume. Three properties make that possible:
//
// * a record is stored in the file named after the record's own UTC day:
//   `LogManager::write_line_for_date` derives the file date from `timestamp`/`createdAt`, and the
//   migration batches in `storage::database_cleanup` keep both fields identical, so a newer day
//   file only holds newer `createdAt` values;
// * inside one day the file name says nothing about ordering, so a whole day is always read;
// * inside one segment (daily file or archive member) the JSONL is append-only, so the newest
//   records sit at the end; a segment larger than the remaining budget is therefore read from its
//   tail (`read_daily_log_file`, `read_archive_member`).
//
// Sources are therefore visited newest day first and a read stops once nothing left in an older day
// can outrank the events already collected for the page. A stop is also refused when the weakest
// retained record is older than the next unread day: that is what a migrated record with an old
// timestamp inside a newer file looks like, and reading further is the only safe answer.
// ---------------------------------------------------------------------------------------------

mod export;
#[cfg(test)]
#[path = "logs/logs_tests.rs"]
mod logs_tests;
mod reader;
mod writer;

pub use export::{
    ExtraLogExportEntry, LogDateRange, LogExport, LogExportError, archive_dir, export_logs,
    log_dir, log_file_name,
};
use export::{
    add_days, format_log_date, log_segment_file_name, parse_daily_log_name, parse_date,
    verify_archive, zip_io_error,
};
#[cfg(test)]
use export::{export_log_snapshot, redact_jsonl_bytes, snapshot_export_sources};
#[cfg(test)]
use reader::{
    ScanControl, ScanItem, read_activity_events, read_archive_member, read_audit_events,
    read_daily_log_file, read_scan_job_events, sort_audit_events,
};
use reader::{
    read_activity_events_from_sources, read_audit_events_from_sources, read_record_ids,
    read_scan_job_events_from_sources, snapshot_log_sources, verify_expected_log_ids,
};
use writer::LogManager;
pub(crate) use writer::LogWriter;
