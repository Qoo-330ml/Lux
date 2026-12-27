//! Structured Hexgate narrative logging (`hexgate.log.v1`) and sensitive share-secret redaction,
//! aligned with Go's `internal/hexlog/hexlog.go` and `notification.RedactSensitiveShareSecrets`.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema version matching Go's `hexlog.SchemaVersion`.
pub const HEXLOG_SCHEMA_VERSION: &str = "hexgate.log.v1";

const MAX_EMBEDDED_FILES: usize = 50;

/// Sink trait for emitting structured Hexgate log events.
pub trait HexLogSink {
    fn log_system(
        &self,
        level: &str,
        category: &str,
        message: &str,
        metadata: Option<&HexLogPayload>,
    );
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HexLogFact {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mono: bool,
}

impl HexLogFact {
    pub fn text(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into().trim().to_owned(),
            value: value.into().trim().to_owned(),
            mono: false,
        }
    }

    pub fn mono(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into().trim().to_owned(),
            value: value.into().trim().to_owned(),
            mono: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HexLogEvidenceGroup {
    pub title: String,
    pub items: Vec<HexLogFact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HexLogPathFlow {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HexLogMetric {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tone: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HexLogFileDetail {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub size_bytes: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pickcode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha1: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HexLogPayload {
    pub schema: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub duration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<HexLogPathFlow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<HexLogMetric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<HexLogEvidenceGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<HexLogFileDetail>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub total_files: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written: Option<Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub media_type: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, Value>,
}

impl HexLogPayload {
    pub fn data_string(&self, key: &str) -> String {
        match self.data.get(key) {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }
    }

    pub fn data_i64(&self, key: &str) -> i64 {
        self.data.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    pub fn data_bool(&self, key: &str) -> bool {
        self.data.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
}

/// Fluent builder for Hexgate structured narrative log events (`hexgate.log.v1`).
#[derive(Debug, Clone)]
pub struct HexLogEvent {
    level: String,
    category: String,
    message: String,
    payload: HexLogPayload,
}

impl HexLogEvent {
    pub fn new(
        level: impl Into<String>,
        category: impl Into<String>,
        action: impl Into<String>,
    ) -> Self {
        Self {
            level: level.into().trim().to_owned(),
            category: category.into().trim().to_owned(),
            message: String::new(),
            payload: HexLogPayload {
                schema: HEXLOG_SCHEMA_VERSION.to_owned(),
                action: action.into().trim().to_owned(),
                duration: String::new(),
                flow: None,
                metrics: Vec::new(),
                evidence: Vec::new(),
                files: Vec::new(),
                total_files: 0,
                written: None,
                media_type: String::new(),
                data: BTreeMap::new(),
            },
        }
    }

    pub fn narrative(mut self, message: impl Into<String>) -> Self {
        self.message = message.into().trim().to_owned();
        self
    }

    pub fn flow(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        let from = from.into().trim().to_owned();
        let to = to.into().trim().to_owned();
        if !from.is_empty() || !to.is_empty() {
            self.payload.flow = Some(HexLogPathFlow {
                from,
                to,
                label: String::new(),
            });
        }
        self
    }

    pub fn flow_labeled(
        mut self,
        label: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Self {
        let from = from.into().trim().to_owned();
        let to = to.into().trim().to_owned();
        if !from.is_empty() || !to.is_empty() {
            self.payload.flow = Some(HexLogPathFlow {
                label: label.into().trim().to_owned(),
                from,
                to,
            });
        }
        self
    }

    pub fn duration(mut self, d: Duration) -> Self {
        if !d.is_zero() {
            self.payload.duration = format_duration(d);
        }
        self
    }

    pub fn duration_text(mut self, text: impl Into<String>) -> Self {
        let t = text.into().trim().to_owned();
        if !t.is_empty() {
            self.payload.duration = t;
        }
        self
    }

    pub fn metric(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
        self.push_metric(label.into(), value.into(), String::new());
        self
    }

    pub fn metric_with_tone(
        mut self,
        label: impl Into<String>,
        value: impl Into<String>,
        tone: impl Into<String>,
    ) -> Self {
        self.push_metric(label.into(), value.into(), tone.into());
        self
    }

    fn push_metric(&mut self, label: String, value: String, tone: String) {
        let label = label.trim().to_owned();
        let value = value.trim().to_owned();
        if !label.is_empty() && !value.is_empty() {
            self.payload.metrics.push(HexLogMetric {
                label,
                value,
                tone: tone.trim().to_owned(),
            });
        }
    }

    pub fn group(
        mut self,
        title: impl Into<String>,
        facts: impl IntoIterator<Item = HexLogFact>,
    ) -> Self {
        let raw_title = title.into();
        let title = if raw_title.trim().is_empty() {
            "详情".to_owned()
        } else {
            raw_title.trim().to_owned()
        };
        let items: Vec<HexLogFact> = facts
            .into_iter()
            .filter_map(|f| {
                let lbl = f.label.trim().to_owned();
                let val = f.value.trim().to_owned();
                if lbl.is_empty() || val.is_empty() {
                    None
                } else {
                    Some(HexLogFact {
                        label: lbl,
                        value: val,
                        mono: f.mono,
                    })
                }
            })
            .collect();
        if items.is_empty() {
            return self;
        }
        if let Some(existing) = self.payload.evidence.iter_mut().find(|g| g.title == title) {
            existing.items.extend(items);
        } else {
            self.payload
                .evidence
                .push(HexLogEvidenceGroup { title, items });
        }
        self
    }

    pub fn error_message(self, err: impl Into<String>) -> Self {
        let msg = err.into();
        if msg.trim().is_empty() {
            return self;
        }
        self.group("诊断", [HexLogFact::mono("错误详情", msg)])
    }

    pub fn files(mut self, details: impl IntoIterator<Item = HexLogFileDetail>) -> Self {
        let mut cleaned: Vec<HexLogFileDetail> = details
            .into_iter()
            .filter_map(|mut d| {
                if d.size.is_empty() && d.size_bytes > 0 {
                    d.size = format_bytes(d.size_bytes);
                }
                if d.name.is_empty() && !d.to.is_empty() {
                    d.name = path_leaf(&d.to);
                } else if d.name.is_empty() && !d.from.is_empty() {
                    d.name = path_leaf(&d.from);
                }
                if d.name.is_empty()
                    && d.from.is_empty()
                    && d.to.is_empty()
                    && d.file_id.is_empty()
                {
                    None
                } else {
                    Some(d)
                }
            })
            .collect();
        if cleaned.is_empty() {
            return self;
        }
        self.payload.total_files = cleaned.len();
        if cleaned.len() > MAX_EMBEDDED_FILES {
            cleaned.truncate(MAX_EMBEDDED_FILES);
        }
        self.payload.files = cleaned;
        self
    }

    pub fn with_written(mut self, written: Option<Value>, media_type: impl Into<String>) -> Self {
        if let Some(w) = written {
            self.payload.written = Some(w);
        }
        let mt = media_type.into().trim().to_owned();
        if !mt.is_empty() {
            self.payload.media_type = mt;
        }
        self
    }

    pub fn data(mut self, key: impl Into<String>, value: Value) -> Self {
        let k = key.into().trim().to_owned();
        if !k.is_empty() && !value.is_null() {
            self.payload.data.insert(k, value);
        }
        self
    }

    pub fn level(&self) -> &str {
        &self.level
    }

    pub fn category(&self) -> &str {
        &self.category
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn payload(&self) -> Option<&HexLogPayload> {
        let p = &self.payload;
        if p.action.is_empty()
            && p.duration.is_empty()
            && p.flow.is_none()
            && p.metrics.is_empty()
            && p.evidence.is_empty()
            && p.files.is_empty()
            && p.written.is_none()
            && p.media_type.is_empty()
            && p.data.is_empty()
        {
            None
        } else {
            Some(p)
        }
    }

    pub fn metadata_json(&self) -> String {
        self.payload()
            .and_then(|p| serde_json::to_string(p).ok())
            .unwrap_or_default()
    }

    /// Serialize the structured `hexgate.log.v1` payload directly into a `serde_json::Value`
    /// for callers (such as `hexgate-server`'s `emit_system_log`) that accept `Option<Value>`.
    pub fn metadata_value(&self) -> Option<Value> {
        self.payload().and_then(|p| serde_json::to_value(p).ok())
    }

    pub fn emit(&self, sink: &dyn HexLogSink) {
        if self.message.trim().is_empty() {
            return;
        }
        sink.log_system(&self.level, &self.category, &self.message, self.payload());
    }
}

/// Convenience alias matching Go's `hexlog.Event`.
pub type Event = HexLogEvent;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexLogCountPart<'a> {
    pub label: &'a str,
    pub count: usize,
    pub unit: &'a str,
}

/// Parse a `hexgate.log.v1` JSON payload string.
pub fn parse_hexlog_payload(raw_json: &str) -> Option<HexLogPayload> {
    let trimmed = raw_json.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let payload: HexLogPayload = serde_json::from_str(trimmed).ok()?;
    (payload.schema == HEXLOG_SCHEMA_VERSION).then_some(payload)
}

/// Redact 115 share URLs, access/extraction codes, magnet links, and ed2k links,
/// matching Go's `notification.RedactSensitiveShareSecrets`.
pub fn redact_sensitive_share_secrets(text: &str) -> String {
    let step1 = redact_115_share_urls(text);
    let step2 = redact_offline_links(&step1);
    redact_access_codes(&step2)
}

fn redact_115_share_urls(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let scheme_len = if starts_with_ignore_ascii_case(rest, "https://") {
            8
        } else if starts_with_ignore_ascii_case(rest, "http://") {
            7
        } else {
            0
        };
        if scheme_len > 0 {
            let after_scheme = &rest[scheme_len..];
            let host_len = if starts_with_ignore_ascii_case(after_scheme, "115.com/s/") {
                10
            } else if starts_with_ignore_ascii_case(after_scheme, "115cdn.com/s/") {
                13
            } else {
                0
            };
            if host_len > 0 {
                let code_start = i + scheme_len + host_len;
                let mut end = code_start;
                while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                    end += 1;
                }
                if end > code_start {
                    if end < bytes.len() && bytes[end] == b'?' {
                        while end < bytes.len() {
                            let ch = input[end..].chars().next().unwrap();
                            if ch.is_whitespace() {
                                break;
                            }
                            end += ch.len_utf8();
                        }
                    }
                    out.push_str("[115分享链接已隐藏]");
                    i = end;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_offline_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let matched_prefix = if starts_with_ignore_ascii_case(rest, "magnet:?xt=urn:btih:") {
            let after = i + "magnet:?xt=urn:btih:".len();
            after < bytes.len() && bytes[after].is_ascii_alphanumeric()
        } else if starts_with_ignore_ascii_case(rest, "ed2k://|file|") {
            let after = i + "ed2k://|file|".len();
            after < bytes.len() && !input[after..].chars().next().is_none_or(char::is_whitespace)
        } else {
            false
        };

        if matched_prefix {
            let mut end = i;
            while end < bytes.len() {
                let ch = input[end..].chars().next().unwrap();
                if ch.is_whitespace() {
                    break;
                }
                end += ch.len_utf8();
            }
            out.push_str("[离线链接已隐藏]");
            i = end;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_access_codes(input: &str) -> String {
    const LABELS: &[&str] = &["提取码", "访问码", "密码", "password", "pwd"];

    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let matched_label_len = LABELS
            .iter()
            .find(|&&lbl| starts_with_ignore_ascii_case(rest, lbl))
            .map(|lbl| lbl.len());

        if let Some(lbl_len) = matched_label_len {
            let mut pos = i + lbl_len;
            // Optional whitespace
            while pos < input.len() {
                let ch = input[pos..].chars().next().unwrap();
                if ch.is_whitespace() {
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            // Optional separator: ':', '：', '='
            if pos < input.len() {
                let ch = input[pos..].chars().next().unwrap();
                if matches!(ch, ':' | '：' | '=') {
                    pos += ch.len_utf8();
                }
            }
            // Optional whitespace after separator
            while pos < input.len() {
                let ch = input[pos..].chars().next().unwrap();
                if ch.is_whitespace() {
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            // Secret code: 4..=16 ASCII alphanumerics
            let code_start = pos;
            let mut code_end = code_start;
            while code_end < input.len()
                && code_end - code_start < 16
                && input.as_bytes()[code_end].is_ascii_alphanumeric()
            {
                code_end += 1;
            }
            if code_end - code_start >= 4 {
                out.push_str(&input[i..code_start]);
                out.push_str("****");
                i = code_end;
                continue;
            }
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

pub fn parse_media_resource(raw: &str) -> (&'static str, String) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("媒体", String::new());
    }
    if starts_with_ignore_ascii_case(trimmed, "tv:") {
        return ("剧集", trimmed[3..].trim().to_owned());
    }
    if starts_with_ignore_ascii_case(trimmed, "movie:") {
        return ("电影", trimmed[6..].trim().to_owned());
    }
    if starts_with_ignore_ascii_case(trimmed, "anime:") {
        return ("番剧", trimmed[6..].trim().to_owned());
    }
    ("媒体", trimmed.to_owned())
}

pub fn media_type_label(media_type: &str) -> &'static str {
    match media_type.trim().to_ascii_lowercase().as_str() {
        "tv" | "series" | "show" => "剧集",
        "movie" | "film" => "电影",
        _ => "媒体",
    }
}

pub fn format_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    const TB: f64 = 1024.0 * GB;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_duration(d: Duration) -> String {
    if d.is_zero() {
        return String::new();
    }
    if d < Duration::from_secs(1) {
        let ms = d.as_millis();
        if ms < 1 {
            return "<1ms".to_owned();
        }
        return format!("{ms}ms");
    }
    if d < Duration::from_secs(60) {
        return format!("{:.1}s", d.as_secs_f64());
    }
    let total_secs = d.as_secs();
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins < 60 {
        if secs == 0 {
            return format!("{mins}m");
        }
        return format!("{mins}m {secs}s");
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    format!("{hours}h {rem_mins}m {secs}s")
}

pub fn summarize_counts(parts: &[HexLogCountPart<'_>]) -> String {
    let mut out = Vec::new();
    for p in parts {
        if p.count == 0 || p.label.trim().is_empty() {
            continue;
        }
        if !p.unit.trim().is_empty() {
            out.push(format!("{} {} {}", p.label, p.count, p.unit));
        } else {
            out.push(format!("{} {}", p.label, p.count));
        }
    }
    out.join("、")
}

pub fn path_leaf(p: &str) -> String {
    let clean = p.trim().replace('\\', "/");
    let clean = clean.trim_end_matches('/');
    if clean.is_empty() {
        return String::new();
    }
    clean.rsplit('/').next().unwrap_or(clean).to_owned()
}

pub fn media_path_label(p: &str) -> String {
    let clean = p.trim().replace('\\', "/");
    let clean = clean.trim_end_matches('/');
    if clean.is_empty() {
        return String::new();
    }
    let leaf = path_leaf(clean);
    if !is_season_folder_leaf(&leaf) {
        return leaf;
    }
    let parent_dir = clean.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    let parent = path_leaf(parent_dir);
    if parent.is_empty() || parent == "." || is_generic_media_root_name(&parent) {
        return leaf;
    }
    format!("{parent} / {leaf}")
}

fn is_season_folder_leaf(name: &str) -> bool {
    let s = name.trim().to_ascii_lowercase();
    if s.is_empty() {
        return false;
    }
    if matches!(
        s.as_str(),
        "specials" | "special" | "特别篇" | "番外" | "番外篇"
    ) {
        return true;
    }
    if let Some(rest) = s.strip_prefix("season") {
        let r = rest.trim();
        return !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = s.strip_prefix('s')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if let Some(mid) = s.strip_prefix('第').and_then(|x| x.strip_suffix('季')) {
        return !mid.trim().is_empty();
    }
    false
}

fn is_generic_media_root_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "media"
            | "strm"
            | "video"
            | "videos"
            | "tv"
            | "movie"
            | "movies"
            | "anime"
            | "show"
            | "shows"
            | "concert"
            | "每日更新"
    )
}

pub fn category_label(category: &str) -> String {
    match category.trim().to_ascii_lowercase().as_str() {
        "system" | "" => "系统".to_owned(),
        "115" | "115open" => "115".to_owned(),
        "playback" | "playback_route" => "播放".to_owned(),
        "strm" => "STRM".to_owned(),
        "organizer" => "整理".to_owned(),
        "subscription" => "订阅".to_owned(),
        "emby" => "Emby".to_owned(),
        "upload" => "上传".to_owned(),
        "download" => "下载".to_owned(),
        "file" => "文件".to_owned(),
        "ban" => "风控".to_owned(),
        "user" | "auth" | "profile" => "用户".to_owned(),
        "wechatwork" => "企微".to_owned(),
        "hexpool" => "HexPool".to_owned(),
        "caddy" => "Caddy".to_owned(),
        "cron" => "定时".to_owned(),
        "proxy" => "代理".to_owned(),
        _ => category.trim().to_owned(),
    }
}

pub fn normalize_level_label(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "warning" | "warn" => "WARN",
        "error" | "err" => "ERROR",
        "success" | "ok" => "SUCCESS",
        "debug" => "DEBUG",
        _ => "INFO",
    }
}

/// Single log row passed to [`format_narrative_export`].
#[derive(Debug, Clone, Copy)]
pub struct HexLogExportEntry<'a> {
    pub timestamp: &'a str,
    pub level: &'a str,
    pub category: &'a str,
    pub message: &'a str,
    pub metadata_json: &'a str,
}

/// Render a log entry in Hexgate's narrative + evidence-chain text format.
pub fn format_narrative_entry(
    ts: DateTime<Local>,
    level: &str,
    category: &str,
    message: &str,
    metadata_json: &str,
) -> String {
    let time_text = ts.format("%Y-%m-%d %H:%M:%S").to_string();
    format_narrative_entry_with_time(&time_text, level, category, message, metadata_json)
}

/// Render a log entry from a stored timestamp string (RFC3339 or `%Y-%m-%d %H:%M:%S`)
/// in Hexgate's Chinese narrative + evidence-chain export format.
pub fn format_narrative_entry_str(
    timestamp: &str,
    level: &str,
    category: &str,
    message: &str,
    metadata_json: &str,
) -> String {
    let time_text = format_export_timestamp(timestamp);
    format_narrative_entry_with_time(&time_text, level, category, message, metadata_json)
}

/// Format a batch of log entries into Hexgate's `.log` narrative export document
/// (entries separated by blank lines with trailing newline, matching Go's `internal/server/logs.go`).
pub fn format_narrative_export<'a>(
    entries: impl IntoIterator<Item = HexLogExportEntry<'a>>,
) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for entry in entries {
        if count > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&format_narrative_entry_str(
            entry.timestamp,
            entry.level,
            entry.category,
            entry.message,
            entry.metadata_json,
        ));
        count += 1;
    }
    if count > 0 {
        out.push('\n');
    }
    out
}

fn format_export_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string();
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        if let Some(local) = Local.from_local_datetime(&naive).earliest() {
            return local.format("%Y-%m-%d %H:%M:%S").to_string();
        }
        return naive.format("%Y-%m-%d %H:%M:%S").to_string();
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f") {
        if let Some(local) = Local.from_local_datetime(&naive).earliest() {
            return local.format("%Y-%m-%d %H:%M:%S").to_string();
        }
        return naive.format("%Y-%m-%d %H:%M:%S").to_string();
    }
    trimmed.to_owned()
}

fn format_narrative_entry_with_time(
    time_text: &str,
    level: &str,
    category: &str,
    message: &str,
    metadata_json: &str,
) -> String {
    let lvl = normalize_level_label(level);
    let cat_label = category_label(category);

    let mut out = format!("◈ Hexgate · {time_text} · {cat_label} [{lvl}]\n");

    if let Some(payload) = parse_hexlog_payload(metadata_json) {
        out.push_str(message.trim());
        out.push('\n');

        if !payload.files.is_empty() {
            let limit = payload.files.len().min(5);
            let mut parts = Vec::with_capacity(limit);
            for f in &payload.files[..limit] {
                let mut item = if !f.name.is_empty() {
                    f.name.clone()
                } else if !f.to.is_empty() {
                    path_leaf(&f.to)
                } else {
                    path_leaf(&f.from)
                };
                if !f.size.is_empty() {
                    item = format!("{item}（{}）", f.size);
                }
                if !f.status.is_empty() && f.status != "ok" && f.status != "success" {
                    item = format!("{item} [{}]", f.status);
                }
                parts.push(item);
            }
            let total = payload.total_files.max(payload.files.len());
            let extra = if total > limit {
                format!(" 等共 {total} 项")
            } else {
                String::new()
            };
            out.push_str(&format!("  · 文件：{}{extra}\n", parts.join("、")));
        }

        if let Some(flow) = &payload.flow
            && (!flow.from.is_empty() || !flow.to.is_empty())
        {
            let label = if flow.label.is_empty() {
                "路径"
            } else {
                flow.label.as_str()
            };
            if !flow.from.is_empty() && !flow.to.is_empty() {
                out.push_str(&format!("  · {label}：{} ➔ {}\n", flow.from, flow.to));
            } else if !flow.to.is_empty() {
                out.push_str(&format!("  · {label}：{}\n", flow.to));
            } else {
                out.push_str(&format!("  · {label}：{}\n", flow.from));
            }
        }

        for g in &payload.evidence {
            if g.items.is_empty() {
                continue;
            }
            let parts: Vec<String> = g
                .items
                .iter()
                .map(|it| format!("{} {}", it.label, it.value))
                .collect();
            out.push_str(&format!("  · {}：{}\n", g.title, parts.join(" · ")));
        }

        if !payload.metrics.is_empty() {
            let parts: Vec<String> = payload
                .metrics
                .iter()
                .map(|m| format!("{} {}", m.label, m.value))
                .collect();
            out.push_str(&format!("  · 指标：{}\n", parts.join(" · ")));
        }

        return out.trim_end_matches('\n').to_owned();
    }

    let trimmed_msg = message.trim();
    if trimmed_msg.contains(" | ") {
        let mut segs = trimmed_msg.split(" | ");
        if let Some(first) = segs.next() {
            out.push_str(first.trim());
            out.push('\n');
        }
        let mut details = Vec::new();
        for seg in segs {
            let seg = seg.trim();
            if seg.is_empty() {
                continue;
            }
            if let Some((k, v)) = seg.split_once('=')
                && !k.trim().is_empty()
                && !v.trim().is_empty()
            {
                details.push(format!("{} {}", k.trim(), v.trim()));
                continue;
            }
            details.push(seg.to_owned());
        }
        if !details.is_empty() {
            out.push_str(&format!("  · 明细：{}\n", details.join(" · ")));
        }
    } else {
        out.push_str(trimmed_msg);
        out.push('\n');
    }

    let raw_meta = metadata_json.trim();
    if !raw_meta.is_empty() && raw_meta != "{}" && raw_meta != "null" {
        out.push_str(&format!("  · 附加：{raw_meta}\n"));
    }
    out.trim_end_matches('\n').to_owned()
}

fn is_false(v: &bool) -> bool {
    !*v
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_115_share_urls_codes_magnets_and_ed2k() {
        let raw = "转存 https://115.com/s/sw3abc123?password=9x8y 提取码：a1b2 或 https://115cdn.com/s/xyz99 访问码: Z9Y8 或 magnet:?xt=urn:btih:deadbeef123456&dn=x 或 ed2k://|file|Movie.mkv|1234|ABCDEF1234567890ABCDEF1234567890|/";
        let clean = redact_sensitive_share_secrets(raw);
        assert!(!clean.contains("sw3abc123"));
        assert!(!clean.contains("9x8y"));
        assert!(!clean.contains("a1b2"));
        assert!(!clean.contains("xyz99"));
        assert!(!clean.contains("Z9Y8"));
        assert!(!clean.contains("deadbeef"));
        assert!(!clean.contains("ABCDEF1234567890"));
        assert!(clean.contains("[115分享链接已隐藏]"));
        assert!(clean.contains("[离线链接已隐藏]"));
        assert!(clean.contains("提取码：****"));
        assert!(clean.contains("访问码: ****"));
    }

    #[test]
    fn builds_and_renders_structured_hexlog_event() {
        let ev = HexLogEvent::new("info", "organizer", "organizer.move")
            .narrative("已整理 1 个文件")
            .flow("/inbox/demo.mkv", "/tv/Show/Season 1/demo.mkv")
            .duration(Duration::from_millis(312))
            .metric("文件", "1 个")
            .group(
                "归属",
                [
                    HexLogFact::text("媒体", "TMDB 94664"),
                    HexLogFact::text("空值应忽略", ""),
                ],
            )
            .files([HexLogFileDetail {
                name: "demo.mkv".into(),
                size_bytes: 1_975_684_956,
                ..Default::default()
            }]);

        let json = ev.metadata_json();
        let parsed = parse_hexlog_payload(&json).unwrap();
        assert_eq!(parsed.schema, HEXLOG_SCHEMA_VERSION);
        assert_eq!(parsed.evidence[0].items.len(), 1);

        let rendered = format_narrative_entry(
            Local::now(),
            ev.level(),
            ev.category(),
            ev.message(),
            &json,
        );
        assert!(rendered.contains("整理 [INFO]"));
        assert!(rendered.contains("demo.mkv（1.84 GB）"));
        assert!(rendered.contains("/inbox/demo.mkv ➔ /tv/Show/Season 1/demo.mkv"));
        assert!(!rendered.contains("空值应忽略"));

        let meta_val = ev.metadata_value().unwrap();
        assert_eq!(meta_val["schema"], HEXLOG_SCHEMA_VERSION);
        assert_eq!(meta_val["action"], "organizer.move");

        let exported = format_narrative_export([
            HexLogExportEntry {
                timestamp: "2026-12-26 10:20:30",
                level: ev.level(),
                category: ev.category(),
                message: ev.message(),
                metadata_json: &json,
            },
            HexLogExportEntry {
                timestamp: "2026-12-26T10:21:00Z",
                level: "warn",
                category: "strm",
                message: "跳过孤儿清理 | 原因=多任务共用目录",
                metadata_json: "",
            },
        ]);
        assert!(exported.contains("◈ Hexgate · 2026-12-26 10:20:30 · 整理 [INFO]"));
        assert!(exported.contains("\n\n◈ Hexgate · "));
        assert!(exported.contains("STRM [WARN]"));
        assert!(exported.contains("  · 明细：原因 多任务共用目录"));
        assert!(exported.ends_with('\n'));
    }

    #[test]
    fn parse_media_resource_handles_cjk_without_panicking() {
        assert_eq!(parse_media_resource("A电影"), ("媒体", "A电影".to_owned()));
        assert_eq!(
            parse_media_resource("1234电影"),
            ("媒体", "1234电影".to_owned())
        );
        assert_eq!(parse_media_resource("电影"), ("媒体", "电影".to_owned()));
        assert_eq!(
            parse_media_resource("TV: 进击的巨人"),
            ("剧集", "进击的巨人".to_owned())
        );
        assert_eq!(
            parse_media_resource("Movie: 流浪地球"),
            ("电影", "流浪地球".to_owned())
        );
        assert_eq!(
            parse_media_resource("ANIME: 葬送的芙莉莲"),
            ("番剧", "葬送的芙莉莲".to_owned())
        );
        assert_eq!(parse_media_resource("   "), ("媒体", String::new()));
    }
}
