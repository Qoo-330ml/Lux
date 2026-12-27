//! Runtime `DEBUG_115` toggle and bounded, secret-sanitized 115 request trace ring.
//!
//! When `is_debug_115_enabled()` is `false` (default unless `DEBUG_115=1|true` in env),
//! checking the toggle is a single relaxed atomic load with zero heap allocations.
//! When enabled, SDK / Driver / OpenAPI / Pool paths emit structured tracing logs and record
//! sanitized [`Debug115Event`] entries (never storing raw cookies, Bearer tokens, passwords,
//! or sensitive query parameters).

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use url::Url;

/// Maximum number of recent debug trace events retained in memory.
pub const DEBUG_115_RING_CAPACITY: usize = 256;

const MAX_DETAIL_CHARS: usize = 512;

/// A single sanitized 115 API / driver / OpenAPI debug trace event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Debug115Event {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub source: String,
    pub account: String,
    pub method: String,
    pub endpoint: String,
    pub status: u16,
    pub duration_ms: u64,
    pub ok: bool,
    pub detail: String,
}

impl Debug115Event {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: impl Into<String>,
        account: impl Into<String>,
        method: impl Into<String>,
        endpoint: impl Into<String>,
        status: u16,
        duration_ms: u64,
        ok: bool,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            seq: 0,
            timestamp_ms: 0,
            source: source.into(),
            account: account.into(),
            method: method.into(),
            endpoint: endpoint.into(),
            status,
            duration_ms,
            ok,
            detail: detail.into(),
        }
    }
}

static DEBUG_115_ENABLED: OnceLock<AtomicBool> = OnceLock::new();
static DEBUG_115_SEQ: AtomicU64 = AtomicU64::new(1);
static DEBUG_115_RING: OnceLock<Mutex<VecDeque<Debug115Event>>> = OnceLock::new();

fn debug_flag() -> &'static AtomicBool {
    DEBUG_115_ENABLED.get_or_init(|| {
        let initial = std::env::var("DEBUG_115")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        AtomicBool::new(initial)
    })
}

fn debug_ring() -> &'static Mutex<VecDeque<Debug115Event>> {
    DEBUG_115_RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(DEBUG_115_RING_CAPACITY)))
}

/// Enable or disable process-wide 115 debug request tracing at runtime.
pub fn set_debug_115_enabled(enabled: bool) {
    debug_flag().store(enabled, Ordering::Release);
    tracing::info!(
        target: "hexgate_p115::debug",
        enabled,
        "DEBUG_115 runtime toggle updated"
    );
}

/// Report whether process-wide 115 debug tracing is currently active.
#[inline]
pub fn is_debug_115_enabled() -> bool {
    debug_flag().load(Ordering::Acquire)
}

fn is_sensitive_param_key(key: &str) -> bool {
    let low = key.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "access_token"
            | "refresh_token"
            | "token"
            | "cookie"
            | "cookies"
            | "password"
            | "pwd"
            | "passkey"
            | "sign"
            | "signature"
            | "key"
            | "api_key"
            | "apikey"
            | "secret"
            | "client_secret"
            | "auth"
            | "authorization"
            | "seid"
            | "cid"
            | "uid"
            | "kid"
            | "code_verifier"
            | "receive_code"
    ) || low.contains("token")
        || low.contains("secret")
        || low.contains("password")
        || low.contains("cookie")
}

/// Redact sensitive query parameters and credentials from a URL or path before logging.
pub fn sanitize_debug_115_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = Url::parse(trimmed) {
        if !parsed.username().is_empty() {
            let _ = parsed.set_username("REDACTED");
        }
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("REDACTED"));
        }
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let key = k.into_owned();
                if is_sensitive_param_key(&key) {
                    (key, "[REDACTED]".to_owned())
                } else {
                    (key, v.into_owned())
                }
            })
            .collect();
        if !pairs.is_empty() {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        return parsed.to_string();
    }
    sanitize_debug_115_text(trimmed)
}

/// Redact raw cookies, Bearer tokens, JSON secret fields, and key=value secrets from freeform text.
pub fn sanitize_debug_115_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut s = trimmed.to_owned();

    // 1. Redact Bearer tokens (case-insensitive)
    s = redact_after_prefix_ci(&s, "bearer ");

    // 2. Redact 115 cookie fields & header-style secrets
    for marker in [
        "cookie:",
        "set-cookie:",
        "authorization:",
        "uid=",
        "cid=",
        "seid=",
        "kid=",
        "access_token=",
        "refresh_token=",
        "token=",
        "password=",
        "pwd=",
        "passkey=",
        "client_secret=",
        "code_verifier=",
    ] {
        s = redact_kv_ci(&s, marker);
    }

    // 3. Redact JSON string fields like "access_token":"..." / "cookie": "..."
    for field in [
        "access_token",
        "refresh_token",
        "token",
        "cookie",
        "password",
        "client_secret",
        "code_verifier",
        "seid",
        "kid",
    ] {
        s = redact_json_field_ci(&s, field);
    }

    if s.chars().count() > MAX_DETAIL_CHARS {
        let mut truncated: String = s.chars().take(MAX_DETAIL_CHARS).collect();
        truncated.push_str("...");
        truncated
    } else {
        s
    }
}

fn redact_after_prefix_ci(input: &str, prefix_lower: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let plen = prefix_lower.len();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find(prefix_lower) {
        let start = pos + rel;
        out.push_str(&input[pos..start + plen]);
        out.push_str("[REDACTED]");
        let mut end = start + plen;
        while end < input.len() {
            let b = input.as_bytes()[end];
            if b.is_ascii_whitespace() || matches!(b, b';' | b',' | b'"' | b'\'' | b')' | b'}') {
                break;
            }
            end += 1;
        }
        pos = end;
    }
    out.push_str(&input[pos..]);
    out
}

fn redact_kv_ci(input: &str, marker_lower: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let mlen = marker_lower.len();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find(marker_lower) {
        let start = pos + rel;
        // Avoid matching mid-identifier (e.g. "guid=" matching "uid=")
        if start > 0 {
            let prev = input.as_bytes()[start - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                out.push_str(&input[pos..start + mlen]);
                pos = start + mlen;
                continue;
            }
        }
        out.push_str(&input[pos..start + mlen]);
        let mut val_start = start + mlen;
        while val_start < input.len() && input.as_bytes()[val_start] == b' ' {
            out.push(' ');
            val_start += 1;
        }
        out.push_str("[REDACTED]");
        let mut end = val_start;
        let stop_at_newline_only = marker_lower.ends_with(':');
        while end < input.len() {
            let b = input.as_bytes()[end];
            if stop_at_newline_only {
                if matches!(b, b'\r' | b'\n') {
                    break;
                }
            } else if b.is_ascii_whitespace()
                || matches!(b, b';' | b'&' | b',' | b'"' | b'\'' | b')' | b'}')
            {
                break;
            }
            end += 1;
        }
        pos = end;
    }
    out.push_str(&input[pos..]);
    out
}

fn redact_json_field_ci(input: &str, field_lower: &str) -> String {
    let needle = format!("\"{field_lower}\"");
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find(&needle) {
        let start = pos + rel;
        let after_key = start + needle.len();
        let bytes = input.as_bytes();
        let mut cur = after_key;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if cur >= bytes.len() || bytes[cur] != b':' {
            out.push_str(&input[pos..after_key]);
            pos = after_key;
            continue;
        }
        cur += 1;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if cur >= bytes.len() || bytes[cur] != b'"' {
            out.push_str(&input[pos..cur]);
            pos = cur;
            continue;
        }
        // Copy up to and including opening quote of value
        out.push_str(&input[pos..=cur]);
        out.push_str("[REDACTED]");
        cur += 1;
        let mut escaped = false;
        while cur < bytes.len() {
            let b = bytes[cur];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                out.push('"');
                cur += 1;
                break;
            }
            cur += 1;
        }
        pos = cur;
    }
    out.push_str(&input[pos..]);
    out
}

/// Record a sanitized 115 debug trace event into the process-wide bounded ring buffer
/// and emit a structured `tracing` event when `is_debug_115_enabled()` is true.
///
/// When `DEBUG_115` is disabled, this returns immediately without storing anything.
pub fn record_debug_115_event(mut event: Debug115Event) {
    if !is_debug_115_enabled() {
        return;
    }
    event.seq = DEBUG_115_SEQ.fetch_add(1, Ordering::Relaxed);
    if event.timestamp_ms == 0 {
        event.timestamp_ms = Utc::now().timestamp_millis();
    }
    event.endpoint = sanitize_debug_115_url(&event.endpoint);
    event.detail = sanitize_debug_115_text(&event.detail);

    tracing::info!(
        target: "hexgate_p115::debug",
        seq = event.seq,
        source = %event.source,
        account = %event.account,
        method = %event.method,
        endpoint = %event.endpoint,
        status = event.status,
        duration_ms = event.duration_ms,
        ok = event.ok,
        detail = %event.detail,
        "115 debug trace"
    );

    let mut ring = debug_ring().lock();
    while ring.len() >= DEBUG_115_RING_CAPACITY {
        ring.pop_front();
    }
    ring.push_back(event);
}

/// List recent sanitized 115 debug trace events (newest first, up to `limit`; `0` returns all).
pub fn list_debug_115_events(limit: usize) -> Vec<Debug115Event> {
    let ring = debug_ring().lock();
    let take = if limit == 0 {
        ring.len()
    } else {
        limit.min(ring.len())
    };
    ring.iter().rev().take(take).cloned().collect()
}

/// Clear all retained 115 debug trace events from the process-wide ring buffer.
pub fn clear_debug_115_events() {
    debug_ring().lock().clear();
}

#[cfg(test)]
pub(crate) static DEBUG_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_urls_cookies_bearer_and_json_secrets() {
        let url = "https://proapi.115.com/open/ufile/downurl?pick_code=abc123&access_token=SECRET_AT&sign=SECRET_SIGN&t=1700000000";
        let clean_url = sanitize_debug_115_url(url);
        assert!(clean_url.contains("pick_code=abc123"));
        assert!(clean_url.contains("t=1700000000"));
        assert!(!clean_url.contains("SECRET_AT"));
        assert!(!clean_url.contains("SECRET_SIGN"));

        let raw = r#"Authorization: Bearer eyJhbGciOi.secret; UID=12345_A1_99; CID=c_secret; SEID=s_secret; {"access_token":"tok_abc","refresh_token":"rt_xyz","ok":true}"#;
        let clean = sanitize_debug_115_text(raw);
        assert!(!clean.contains("eyJhbGciOi"));
        assert!(!clean.contains("12345_A1_99"));
        assert!(!clean.contains("c_secret"));
        assert!(!clean.contains("s_secret"));
        assert!(!clean.contains("tok_abc"));
        assert!(!clean.contains("rt_xyz"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn debug_toggle_and_bounded_ring_work_end_to_end() {
        let _guard = DEBUG_TEST_LOCK.lock();
        clear_debug_115_events();
        set_debug_115_enabled(false);
        assert!(!is_debug_115_enabled());

        record_debug_115_event(Debug115Event::new(
            "sdk",
            "main",
            "GET",
            "https://webapi.115.com/files",
            200,
            12,
            true,
            "should be ignored while disabled",
        ));
        assert!(list_debug_115_events(10).is_empty());

        set_debug_115_enabled(true);
        assert!(is_debug_115_enabled());
        for i in 0..(DEBUG_115_RING_CAPACITY + 20) {
            record_debug_115_event(Debug115Event::new(
                "sdk",
                "main",
                "GET",
                format!("https://webapi.115.com/files?page={i}&token=secret_{i}"),
                200,
                5,
                true,
                format!("UID=999_A1_1; ok #{i}"),
            ));
        }

        let all = list_debug_115_events(0);
        assert_eq!(all.len(), DEBUG_115_RING_CAPACITY);
        // Newest first and fully sanitized
        assert!(all[0].detail.contains(&format!("ok #{}", DEBUG_115_RING_CAPACITY + 19)));
        assert!(!all[0].detail.contains("999_A1_1"));
        assert!(!all[0].endpoint.contains("secret_"));

        let top5 = list_debug_115_events(5);
        assert_eq!(top5.len(), 5);
        assert!(top5[0].seq > top5[4].seq);

        clear_debug_115_events();
        assert!(list_debug_115_events(10).is_empty());
        set_debug_115_enabled(false);
    }
}
