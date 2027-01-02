//! System logs, API request logs, anomaly throttling, and 24h database cleanup repositories.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use hexgate_core::Result;
use sqlx::{QueryBuilder, Sqlite};
use tracing::warn;

use crate::models::*;
use crate::repos::{Store, db_err, now_iso};
use crate::{parse_compat_timestamp, with_busy_retry};

const DEFAULT_LOG_SEARCH_WINDOW_DAYS: i64 = 7;
const MAX_LOG_SEARCH_WINDOW_DAYS: i64 = 30;
const DEFAULT_LOG_EXPORT_LIMIT: i64 = 2000;
const MAX_LOG_EXPORT_LIMIT: i64 = 5000;
const CLEANUP_BATCH_SIZE: i64 = 1000;
const MAX_ANOMALY_NORMALIZED_CHARS: usize = 160;

// =============================================================================
// Log Anomaly Message Normalization & Stable Fingerprinting (Go Parity)
// =============================================================================

/// Pure-Rust FIPS 180-4 SHA-256 (avoids touching workspace `Cargo.lock`).
pub(crate) fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((input.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(input);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0_u32; 64];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0_u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn is_ascii_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric()
}

fn is_ascii_word_boundary_after(bytes: &[u8], end: usize) -> bool {
    end >= bytes.len() || !bytes[end].is_ascii_alphanumeric()
}

fn match_url_end(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    let prefix_len = if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else {
        return None;
    };
    let mut end = i + prefix_len;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b')' | b']' | b'>' | b',') {
            break;
        }
        end += 1;
    }
    if end > i + prefix_len {
        Some(end)
    } else {
        None
    }
}

fn match_iso_timestamp_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !is_ascii_word_boundary_before(bytes, i) || i + 10 > bytes.len() {
        return None;
    }
    let d = &bytes[i..i + 10];
    let is_date = d[0].is_ascii_digit()
        && d[1].is_ascii_digit()
        && d[2].is_ascii_digit()
        && d[3].is_ascii_digit()
        && d[4] == b'-'
        && d[5].is_ascii_digit()
        && d[6].is_ascii_digit()
        && d[7] == b'-'
        && d[8].is_ascii_digit()
        && d[9].is_ascii_digit();
    if !is_date {
        return None;
    }
    let mut end = i + 10;
    // Reject if immediately followed by digit or hex-hyphen (not a date boundary)
    if end < bytes.len() && bytes[end].is_ascii_digit() {
        return None;
    }
    // Optional time portion: ('T' | 't' | ' ') HH:MM:SS
    if end + 9 <= bytes.len()
        && matches!(bytes[end], b'T' | b't' | b' ')
        && bytes[end + 1].is_ascii_digit()
        && bytes[end + 2].is_ascii_digit()
        && bytes[end + 3] == b':'
        && bytes[end + 4].is_ascii_digit()
        && bytes[end + 5].is_ascii_digit()
        && bytes[end + 6] == b':'
        && bytes[end + 7].is_ascii_digit()
        && bytes[end + 8].is_ascii_digit()
    {
        end += 9;
        // Optional fractional seconds (.123456)
        if end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
            end += 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
        }
        // Optional timezone suffix: 'Z', '+HH:MM', '+HHMM', ' +HHMM CST', ' UTC', ' GMT'
        let mut saw_numeric_offset = false;
        let tz_start = if end < bytes.len() && bytes[end] == b' ' {
            end + 1
        } else {
            end
        };
        if tz_start < bytes.len()
            && matches!(bytes[tz_start], b'Z' | b'z')
            && is_ascii_word_boundary_after(bytes, tz_start + 1)
        {
            end = tz_start + 1;
        } else if tz_start + 6 <= bytes.len()
            && matches!(bytes[tz_start], b'+' | b'-')
            && bytes[tz_start + 1].is_ascii_digit()
            && bytes[tz_start + 2].is_ascii_digit()
            && bytes[tz_start + 3] == b':'
            && bytes[tz_start + 4].is_ascii_digit()
            && bytes[tz_start + 5].is_ascii_digit()
        {
            end = tz_start + 6;
            saw_numeric_offset = true;
        } else if tz_start + 5 <= bytes.len()
            && matches!(bytes[tz_start], b'+' | b'-')
            && bytes[tz_start + 1].is_ascii_digit()
            && bytes[tz_start + 2].is_ascii_digit()
            && bytes[tz_start + 3].is_ascii_digit()
            && bytes[tz_start + 4].is_ascii_digit()
        {
            end = tz_start + 5;
            saw_numeric_offset = true;
        }
        // Optional trailing timezone abbreviation (e.g. " CST", " UTC", " +08")
        if end + 1 < bytes.len() && bytes[end] == b' ' {
            let abbr_start = end + 1;
            let mut abbr_end = abbr_start;
            while abbr_end < bytes.len()
                && (bytes[abbr_end].is_ascii_alphanumeric()
                    || matches!(bytes[abbr_end], b'+' | b'-'))
            {
                abbr_end += 1;
            }
            let abbr = &bytes[abbr_start..abbr_end];
            let is_utc_gmt = abbr.eq_ignore_ascii_case(b"UTC") || abbr.eq_ignore_ascii_case(b"GMT");
            let is_after_offset_tz = saw_numeric_offset
                && (2..=5).contains(&abbr.len())
                && abbr.iter().all(|&c| {
                    c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, b'+' | b'-')
                });
            if is_utc_gmt || is_after_offset_tz {
                end = abbr_end;
            }
        }
    } else if !is_ascii_word_boundary_after(bytes, end) {
        return None;
    }
    Some(end)
}

fn match_uuid_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !is_ascii_word_boundary_before(bytes, i) || i + 36 > bytes.len() {
        return None;
    }
    let u = &bytes[i..i + 36];
    if u[8] != b'-' || u[13] != b'-' || u[18] != b'-' || u[23] != b'-' {
        return None;
    }
    for (idx, &b) in u.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            continue;
        }
        if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    if !is_ascii_word_boundary_after(bytes, i + 36) {
        return None;
    }
    Some(i + 36)
}

fn match_labeled_pickcode_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !is_ascii_word_boundary_before(bytes, i) {
        return None;
    }
    let rest = &bytes[i..];
    let key_len = if rest.len() >= 9 && rest[..9].eq_ignore_ascii_case(b"pick_code") {
        9
    } else if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"pickcode") {
        8
    } else {
        return None;
    };
    let mut p = i + key_len;
    while p < bytes.len() && bytes[p] == b' ' {
        p += 1;
    }
    if p >= bytes.len() || !matches!(bytes[p], b'=' | b':') {
        return None;
    }
    p += 1;
    while p < bytes.len() && bytes[p] == b' ' {
        p += 1;
    }
    let quote = if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
        let q = bytes[p];
        p += 1;
        Some(q)
    } else {
        None
    };
    let val_start = p;
    while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'_' | b'-')) {
        p += 1;
    }
    if p == val_start {
        return None;
    }
    if let Some(q) = quote
        && p < bytes.len()
        && bytes[p] == q
    {
        p += 1;
    }
    Some(p)
}

fn match_pc_prefixed_pickcode_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !is_ascii_word_boundary_before(bytes, i) || i + 7 > bytes.len() {
        return None;
    }
    if !bytes[i..i + 3].eq_ignore_ascii_case(b"pc_") {
        return None;
    }
    let mut end = i + 3;
    while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        end += 1;
    }
    if end - (i + 3) >= 4 && is_ascii_word_boundary_after(bytes, end) {
        Some(end)
    } else {
        None
    }
}

/// Normalize dynamic tokens in error/exception log messages so repeated failures with varying
/// URLs, timestamps, UUIDs, 115 pickcodes, hex/alphanumeric IDs, or numbers map to the exact
/// same canonical text for anomaly deduplication & throttling.
pub fn normalize_log_anomaly_message(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len().min(MAX_ANOMALY_NORMALIZED_CHARS * 2));
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if b >= 0x80 {
            if let Some(ch) = trimmed[i..].chars().next() {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
                i += ch.len_utf8();
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(end) = match_url_end(bytes, i) {
            out.push_str("<url>");
            i = end;
            continue;
        }
        if let Some(end) = match_iso_timestamp_end(bytes, i) {
            out.push_str("<ts>");
            i = end;
            continue;
        }
        if let Some(end) = match_uuid_end(bytes, i) {
            out.push_str("<uuid>");
            i = end;
            continue;
        }
        if let Some(end) = match_labeled_pickcode_end(bytes, i) {
            out.push_str("pick_code=<pickcode>");
            i = end;
            continue;
        }
        if let Some(end) = match_pc_prefixed_pickcode_end(bytes, i) {
            out.push_str("<pickcode>");
            i = end;
            continue;
        }
        if b.is_ascii_alphanumeric() {
            let mut end = i + 1;
            while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            let tok = &bytes[i..end];
            let all_digits = tok.iter().all(u8::is_ascii_digit);
            let all_hex = tok.len() >= 8 && tok.iter().all(u8::is_ascii_hexdigit);
            let mixed_alnum_id = tok.len() >= 8
                && tok.iter().any(u8::is_ascii_alphabetic)
                && tok.iter().any(u8::is_ascii_digit);

            if all_digits {
                out.push_str("<n>");
            } else if all_hex || mixed_alnum_id {
                out.push_str("<id>");
            } else {
                let mut k = 0;
                while k < tok.len() {
                    if tok[k].is_ascii_digit() {
                        while k < tok.len() && tok[k].is_ascii_digit() {
                            k += 1;
                        }
                        out.push_str("<n>");
                    } else {
                        out.push(tok[k].to_ascii_lowercase() as char);
                        k += 1;
                    }
                }
            }
            i = end;
            continue;
        }
        out.push(b.to_ascii_lowercase() as char);
        i += 1;
    }

    let cleaned = out.trim();
    if cleaned.chars().count() > MAX_ANOMALY_NORMALIZED_CHARS {
        cleaned.chars().take(MAX_ANOMALY_NORMALIZED_CHARS).collect()
    } else {
        cleaned.to_string()
    }
}

/// Build a stable 32-character hex anomaly fingerprint matching Go `BuildLogAnomalyFingerprint`
/// (SHA-256 first 16 bytes over `"{category}|{action}|{normalized_message}"`).
pub fn build_log_anomaly_fingerprint(category: &str, action: &str, message: &str) -> String {
    let norm_cat = category.trim().to_ascii_lowercase();
    let norm_act = action.trim().to_ascii_lowercase();
    let norm_msg = if norm_act.is_empty() {
        normalize_log_anomaly_message(message)
    } else {
        String::new()
    };
    let payload = format!("{norm_cat}|{norm_act}|{norm_msg}");
    let digest = sha256_bytes(payload.as_bytes());
    let mut hex_out = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex_out, "{b:02x}");
    }
    hex_out
}

fn normalize_log_anomaly_fingerprint(fingerprint: &str) -> String {
    let fp = fingerprint.trim();
    if let Some(rest) = fp.strip_prefix("syslog:") {
        let mut parts = rest.splitn(3, ':');
        if let (Some(level), Some(cat), Some(msg)) = (parts.next(), parts.next(), parts.next()) {
            let norm_lvl = level.trim().to_ascii_lowercase();
            let norm_cat = cat.trim().to_ascii_lowercase();
            let norm_msg = normalize_log_anomaly_message(msg);
            return format!("syslog:{norm_lvl}:{norm_cat}:{norm_msg}");
        }
    }
    fp.to_string()
}

fn normalize_log_levels_filter(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in raw.split(',') {
        let t = token.trim().to_ascii_lowercase();
        match t.as_str() {
            "" => continue,
            "warn" | "warning" => {
                if seen.insert("warn".to_string()) {
                    out.push("warn".to_string());
                }
                if seen.insert("warning".to_string()) {
                    out.push("warning".to_string());
                }
            }
            _ => {
                if seen.insert(t.clone()) {
                    out.push(t);
                }
            }
        }
    }
    out
}

fn normalize_log_categories_filter(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in raw.split(',') {
        let c = token.trim().to_ascii_lowercase();
        if !c.is_empty() && seen.insert(c.clone()) {
            out.push(c);
        }
    }
    out
}

fn normalize_search_window_days(days: Option<i64>) -> i64 {
    match days {
        None => DEFAULT_LOG_SEARCH_WINDOW_DAYS,
        Some(d) if d <= 0 || d > MAX_LOG_SEARCH_WINDOW_DAYS => MAX_LOG_SEARCH_WINDOW_DAYS,
        Some(d) => d,
    }
}

fn escape_sql_like_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn push_system_log_filters(
    qb: &mut QueryBuilder<Sqlite>,
    levels: &[String],
    categories: &[String],
    search: Option<&str>,
    search_cutoff_iso: Option<&str>,
    after_id: i64,
) {
    qb.push(" WHERE 1 = 1");
    if after_id > 0 {
        qb.push(" AND id > ");
        qb.push_bind(after_id);
    }
    if !levels.is_empty() {
        qb.push(" AND level IN (");
        let mut sep = qb.separated(", ");
        for l in levels {
            sep.push_bind(l.clone());
        }
        sep.push_unseparated(")");
    }
    if categories.len() == 1 {
        qb.push(" AND category = ");
        qb.push_bind(categories[0].clone());
    } else if categories.len() > 1 {
        qb.push(" AND category IN (");
        let mut sep = qb.separated(", ");
        for c in categories {
            sep.push_bind(c.clone());
        }
        sep.push_unseparated(")");
    } else {
        // Keep literal `category <> 'playback_route'` so SQLite uses partial index `idx_system_logs_visible_created`.
        qb.push(" AND category <> 'playback_route'");
    }
    if let (Some(term), Some(cutoff)) = (search, search_cutoff_iso)
        && !term.is_empty()
    {
        let escaped = escape_sql_like_literal(term);
        let pat = format!("%{escaped}%");
        qb.push(" AND created_at >= ");
        qb.push_bind(cutoff.to_string());
        qb.push(" AND (message LIKE ");
        qb.push_bind(pat.clone());
        qb.push(" ESCAPE '\\' OR metadata LIKE ");
        qb.push_bind(pat);
        qb.push(" ESCAPE '\\')");
    }
}

impl Store {
    /// Batch-insert system logs preserving each entry's original `created_at` timestamp in a single transaction.
    pub async fn insert_system_logs_batch_timed(
        &self,
        entries: &[(SystemLogEntry, String)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            for (e, created_at) in entries {
                let ts = if created_at.trim().is_empty() {
                    now_iso()
                } else {
                    created_at.clone()
                };
                let category = e.category.trim().to_ascii_lowercase();
                sqlx::query(
                    "INSERT INTO system_logs (level, category, message, metadata, created_at) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(&e.level)
                .bind(&category)
                .bind(&e.message)
                .bind(&e.metadata)
                .bind(&ts)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Batch-insert API request logs preserving each entry's original `created_at` timestamp in a single transaction.
    pub async fn insert_api_logs_batch_timed(
        &self,
        entries: &[(ApiRequestLogEntry, String)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            for (e, created_at) in entries {
                let ts = if created_at.trim().is_empty() {
                    now_iso()
                } else {
                    created_at.clone()
                };
                sqlx::query(
                    r#"INSERT INTO api_request_logs
                       (event_type, category, method, url, status_code, driver_type, account_name,
                        duration, is_success, error_msg, request_size, response_size, client_ip, extra, created_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )
                .bind(&e.event_type)
                .bind(&e.category)
                .bind(&e.method)
                .bind(&e.url)
                .bind(e.status_code)
                .bind(&e.driver_type)
                .bind(&e.account_name)
                .bind(e.duration_ms)
                .bind(e.is_success)
                .bind(&e.error_msg)
                .bind(e.request_size)
                .bind(e.response_size)
                .bind(&e.client_ip)
                .bind(&e.extra)
                .bind(&ts)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Structured, paginated query over `system_logs` aligned with Go `GET /api/logs`.
    /// Automatically flushes attached `LogBatcher` before querying, excludes `playback_route` by default,
    /// supports comma-separated `level` & `category`, windowed `search`, `after_id` incremental pull,
    /// anchor-based deep pagination, and aggregated `level_counts`.
    pub async fn query_system_logs(&self, q: SystemLogQuery) -> Result<SystemLogPage> {
        self.flush_logs().await;

        let now = Utc::now();
        let levels = normalize_log_levels_filter(q.level.as_deref());
        let categories = normalize_log_categories_filter(q.category.as_deref());
        let search_trimmed = q.search.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let search_days = normalize_search_window_days(q.days);
        let search_cutoff_iso =
            search_trimmed.map(|_| (now - ChronoDuration::days(search_days)).to_rfc3339());
        let after_id = q.after_id.unwrap_or(0).max(0);
        let limit = q.limit.unwrap_or(50).clamp(1, 500);
        let page = q.page.unwrap_or(1).max(1);
        let offset = (page - 1) * limit;
        let include_total = q.include_total.unwrap_or(true);

        let mut total = 0_i64;
        let mut level_counts: Option<HashMap<String, i64>> = None;

        if include_total {
            // Compute level distribution ignoring `level` filter & `after_id` (matching Go countByLevelWithRaw).
            let mut qb_lvl = QueryBuilder::<Sqlite>::new("SELECT level, COUNT(*) FROM system_logs");
            push_system_log_filters(
                &mut qb_lvl,
                &[],
                &categories,
                search_trimmed,
                search_cutoff_iso.as_deref(),
                0,
            );
            qb_lvl.push(" GROUP BY level");
            let lvl_rows: Vec<(String, i64)> = qb_lvl
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;

            let mut counts: HashMap<String, i64> = HashMap::from([
                ("info".to_string(), 0),
                ("success".to_string(), 0),
                ("warn".to_string(), 0),
                ("error".to_string(), 0),
            ]);
            let mut raw_counts: HashMap<String, i64> = HashMap::new();
            for (lvl, cnt) in lvl_rows {
                *raw_counts.entry(lvl.clone()).or_insert(0) += cnt;
                let norm = match lvl.trim().to_ascii_lowercase().as_str() {
                    "warning" => "warn".to_string(),
                    other => other.to_string(),
                };
                *counts.entry(norm).or_insert(0) += cnt;
            }

            if after_id == 0 {
                if levels.is_empty() {
                    total = raw_counts.values().sum();
                } else {
                    total = levels
                        .iter()
                        .map(|l| raw_counts.get(l).copied().unwrap_or(0))
                        .sum();
                }
            } else {
                let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM system_logs");
                push_system_log_filters(
                    &mut qb_cnt,
                    &levels,
                    &categories,
                    search_trimmed,
                    search_cutoff_iso.as_deref(),
                    after_id,
                );
                let (cnt,): (i64,) = qb_cnt
                    .build_query_as()
                    .fetch_one(self.pool())
                    .await
                    .map_err(db_err)?;
                total = cnt;
            }
            level_counts = Some(counts);
        }

        let rows: Vec<(i64, String, String, String, String, String)> = if after_id > 0 {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT id, created_at, level, category, message, metadata FROM system_logs",
            );
            push_system_log_filters(
                &mut qb,
                &levels,
                &categories,
                search_trimmed,
                search_cutoff_iso.as_deref(),
                after_id,
            );
            qb.push(" ORDER BY id DESC LIMIT ");
            qb.push_bind(limit + 1);
            qb.build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?
        } else if offset == 0 {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT id, created_at, level, category, message, metadata FROM system_logs",
            );
            push_system_log_filters(
                &mut qb,
                &levels,
                &categories,
                search_trimmed,
                search_cutoff_iso.as_deref(),
                0,
            );
            qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
            qb.push_bind(limit);
            qb.build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?
        } else {
            // Deep pagination: narrow index scan for page anchor (id, created_at), then keyset fetch.
            let mut qb_anchor =
                QueryBuilder::<Sqlite>::new("SELECT id, created_at FROM system_logs");
            push_system_log_filters(
                &mut qb_anchor,
                &levels,
                &categories,
                search_trimmed,
                search_cutoff_iso.as_deref(),
                0,
            );
            qb_anchor.push(" ORDER BY created_at DESC, id DESC LIMIT 1 OFFSET ");
            qb_anchor.push_bind(offset);
            let anchor: Option<(i64, String)> = qb_anchor
                .build_query_as()
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
            if let Some((anchor_id, anchor_created)) = anchor {
                let mut qb = QueryBuilder::<Sqlite>::new(
                    "SELECT id, created_at, level, category, message, metadata FROM system_logs",
                );
                push_system_log_filters(
                    &mut qb,
                    &levels,
                    &categories,
                    search_trimmed,
                    search_cutoff_iso.as_deref(),
                    0,
                );
                qb.push(" AND created_at <= ");
                qb.push_bind(anchor_created.clone());
                qb.push(" AND (created_at < ");
                qb.push_bind(anchor_created);
                qb.push(" OR id <= ");
                qb.push_bind(anchor_id);
                qb.push(") ORDER BY created_at DESC, id DESC LIMIT ");
                qb.push_bind(limit);
                qb.build_query_as()
                    .fetch_all(self.pool())
                    .await
                    .map_err(db_err)?
            } else {
                Vec::new()
            }
        };

        let mut truncated = false;
        let mut entries_raw = rows;
        if after_id > 0 && entries_raw.len() as i64 > limit {
            entries_raw.truncate(limit as usize);
            truncated = true;
        }

        let mut latest_id = after_id;
        let entries: Vec<SystemLogItem> = entries_raw
            .into_iter()
            .map(|(id, created_at, level, category, message, metadata)| {
                if id > latest_id {
                    latest_id = id;
                }
                let time = parse_compat_timestamp(&created_at)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or(created_at);
                SystemLogItem {
                    id,
                    time,
                    level,
                    category,
                    message,
                    metadata,
                }
            })
            .collect();

        let total_pages = if include_total {
            ((total + limit - 1) / limit).max(1)
        } else {
            1
        };

        Ok(SystemLogPage {
            entries,
            total,
            page,
            total_pages,
            latest_id,
            truncated,
            level_counts,
        })
    }

    /// Export filtered `system_logs` entries (flushes buffered logs first; default limit 2000, max 5000).
    pub async fn export_system_logs(&self, q: &SystemLogQuery) -> Result<Vec<SystemLogItem>> {
        self.flush_logs().await;

        let now = Utc::now();
        let levels = normalize_log_levels_filter(q.level.as_deref());
        let categories = normalize_log_categories_filter(q.category.as_deref());
        let search_trimmed = q.search.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let search_days = normalize_search_window_days(q.days);
        let search_cutoff_iso =
            search_trimmed.map(|_| (now - ChronoDuration::days(search_days)).to_rfc3339());
        let limit = q
            .limit
            .unwrap_or(DEFAULT_LOG_EXPORT_LIMIT)
            .clamp(1, MAX_LOG_EXPORT_LIMIT);

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT id, created_at, level, category, message, metadata FROM system_logs",
        );
        push_system_log_filters(
            &mut qb,
            &levels,
            &categories,
            search_trimmed,
            search_cutoff_iso.as_deref(),
            0,
        );
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);

        let rows: Vec<(i64, String, String, String, String, String)> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;

        Ok(rows
            .into_iter()
            .map(|(id, created_at, level, category, message, metadata)| {
                let time = parse_compat_timestamp(&created_at)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or(created_at);
                SystemLogItem {
                    id,
                    time,
                    level,
                    category,
                    message,
                    metadata,
                }
            })
            .collect())
    }

    /// Export non-playback-route `system_logs` whose `created_at` falls in `[from_date_prefix,
    /// to_exclusive_date_prefix)` (ISO-8601 UTC date prefix strings such as `"2026-08-08"` and
    /// `"2026-08-10"`), ordered chronologically for unified diagnostic archive export.
    pub async fn export_system_logs_in_utc_range(
        &self,
        from_date_prefix: &str,
        to_exclusive_date_prefix: &str,
        limit: i64,
    ) -> Result<Vec<SystemLogItem>> {
        self.flush_logs().await;
        let limit = limit.clamp(1, MAX_LOG_EXPORT_LIMIT);
        let rows: Vec<(i64, String, String, String, String, String)> = sqlx::query_as(
            "SELECT id, created_at, level, category, message, metadata
             FROM system_logs
             WHERE category <> 'playback_route'
               AND created_at >= ?
               AND created_at < ?
             ORDER BY created_at ASC, id ASC
             LIMIT ?",
        )
        .bind(from_date_prefix)
        .bind(to_exclusive_date_prefix)
        .bind(limit)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;

        Ok(rows
            .into_iter()
            .map(|(id, created_at, level, category, message, metadata)| {
                let time = parse_compat_timestamp(&created_at)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or(created_at);
                SystemLogItem {
                    id,
                    time,
                    level,
                    category,
                    message,
                    metadata,
                }
            })
            .collect())
    }

    // -------------------------------------------------------------------------
    // API Request Logs Queries & Aggregations
    // -------------------------------------------------------------------------

    /// Insert a single `api_request_logs` row with busy retry and return its row ID.
    pub async fn insert_api_request_log(&self, entry: &ApiRequestLogEntry) -> Result<i64> {
        let now = now_iso();
        with_busy_retry(|| async {
            let res = sqlx::query(
                r#"INSERT INTO api_request_logs
                   (event_type, category, method, url, status_code, driver_type, account_name,
                    duration, is_success, error_msg, request_size, response_size, client_ip, extra, created_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            )
            .bind(&entry.event_type)
            .bind(&entry.category)
            .bind(&entry.method)
            .bind(&entry.url)
            .bind(entry.status_code)
            .bind(&entry.driver_type)
            .bind(&entry.account_name)
            .bind(entry.duration_ms)
            .bind(entry.is_success)
            .bind(&entry.error_msg)
            .bind(entry.request_size)
            .bind(entry.response_size)
            .bind(&entry.client_ip)
            .bind(&entry.extra)
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(res.last_insert_rowid())
        })
        .await
    }

    /// List `api_request_logs` filtered by optional HTTP method, URL/path prefix, and minimum
    /// HTTP status code, ordered newest-first. Automatically flushes attached `LogBatcher`.
    pub async fn list_api_request_logs(
        &self,
        method: Option<&str>,
        path_prefix: Option<&str>,
        status_min: Option<i64>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ApiRequestLogRow>> {
        self.flush_logs().await;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM api_request_logs WHERE 1 = 1");
        if let Some(m) = method.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND UPPER(method) = ");
            qb.push_bind(m.to_ascii_uppercase());
        }
        if let Some(prefix) = path_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            let escaped = escape_sql_like_literal(prefix);
            qb.push(" AND url LIKE ");
            qb.push_bind(format!("{escaped}%"));
            qb.push(" ESCAPE '\\'");
        }
        if let Some(min_status) = status_min {
            qb.push(" AND status_code >= ");
            qb.push_bind(min_status);
        }
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit.clamp(1, 1000));
        qb.push(" OFFSET ");
        qb.push_bind(offset.max(0));

        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn query_api_request_logs(
        &self,
        q: &ApiRequestLogQuery,
    ) -> Result<(Vec<ApiRequestLogRow>, i64)> {
        self.flush_logs().await;

        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(v) = q
                .event_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND event_type = ");
                qb.push_bind(v.to_string());
            }
            if let Some(v) = q
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND category = ");
                qb.push_bind(v.to_string());
            }
            if let Some(v) = q
                .driver_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND driver_type = ");
                qb.push_bind(v.to_string());
            }
            if let Some(v) = q
                .account_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND account_name = ");
                qb.push_bind(v.to_string());
            }
            if let Some(ok) = q.is_success {
                qb.push(" AND is_success = ");
                qb.push_bind(ok);
            }
            if let Some(v) = q.search.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let escaped = escape_sql_like_literal(v);
                let like = format!("%{escaped}%");
                qb.push(" AND (url LIKE ");
                qb.push_bind(like.clone());
                qb.push(" ESCAPE '\\' OR error_msg LIKE ");
                qb.push_bind(like.clone());
                qb.push(" ESCAPE '\\' OR extra LIKE ");
                qb.push_bind(like);
                qb.push(" ESCAPE '\\')");
            }
            if let Some(v) = q
                .start_time
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND created_at >= ");
                qb.push_bind(v.to_string());
            }
            if let Some(v) = q
                .end_time
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND created_at <= ");
                qb.push_bind(v.to_string());
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM api_request_logs");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = q.page.unwrap_or(1).max(1);
        let limit = q.limit.unwrap_or(200).clamp(1, 1000);
        let offset = (page - 1) * limit;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM api_request_logs");
        push_where(&mut qb);
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<ApiRequestLogRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    pub async fn get_api_request_stats_by_event_type(
        &self,
        start_time: Option<&str>,
        end_time: Option<&str>,
    ) -> Result<Vec<ApiRequestLogStats>> {
        self.flush_logs().await;
        let mut qb = QueryBuilder::<Sqlite>::new(
            r#"SELECT
                 event_type,
                 category,
                 COUNT(*) AS total_count,
                 COALESCE(SUM(CASE WHEN is_success = 1 THEN 1 ELSE 0 END), 0) AS success_count,
                 COALESCE(SUM(CASE WHEN is_success = 0 THEN 1 ELSE 0 END), 0) AS fail_count,
                 COALESCE(CAST(ROUND(AVG(duration)) AS INTEGER), 0) AS avg_duration,
                 COALESCE(MAX(duration), 0) AS max_duration,
                 COALESCE(MIN(duration), 0) AS min_duration
               FROM api_request_logs WHERE 1 = 1"#,
        );
        if let Some(s) = start_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at >= ");
            qb.push_bind(s);
        }
        if let Some(e) = end_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at <= ");
            qb.push_bind(e);
        }
        qb.push(" GROUP BY event_type, category ORDER BY total_count DESC");

        type RawApiStatsRow = (String, String, i64, i64, i64, i64, i64, i64);
        let rows: Vec<RawApiStatsRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    event_type,
                    category,
                    total_count,
                    success_count,
                    fail_count,
                    avg_duration,
                    max_duration,
                    min_duration,
                )| {
                    let success_rate = if total_count > 0 {
                        (success_count as f64) / (total_count as f64)
                    } else {
                        0.0
                    };
                    ApiRequestLogStats {
                        event_type,
                        category,
                        total_count,
                        success_count,
                        fail_count,
                        success_rate,
                        avg_duration,
                        max_duration,
                        min_duration,
                    }
                },
            )
            .collect())
    }

    pub async fn get_api_request_hourly_count(
        &self,
        start_time: Option<&str>,
        end_time: Option<&str>,
    ) -> Result<Vec<ApiRequestLogHourlyCount>> {
        self.flush_logs().await;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT strftime('%Y-%m-%d %H:00', created_at) AS hour, COUNT(*) AS count, event_type FROM api_request_logs WHERE 1 = 1",
        );
        if let Some(s) = start_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at >= ");
            qb.push_bind(s);
        }
        if let Some(e) = end_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at <= ");
            qb.push_bind(e);
        }
        qb.push(" GROUP BY hour, event_type ORDER BY hour ASC");

        let rows: Vec<(Option<String>, i64, String)> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|(hour, count, event_type)| ApiRequestLogHourlyCount {
                hour: hour.unwrap_or_default(),
                count,
                event_type,
            })
            .collect())
    }

    pub async fn count_api_requests_by_category(
        &self,
        start_time: Option<&str>,
        end_time: Option<&str>,
    ) -> Result<HashMap<String, i64>> {
        self.flush_logs().await;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT category, COUNT(*) FROM api_request_logs WHERE 1 = 1",
        );
        if let Some(s) = start_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at >= ");
            qb.push_bind(s);
        }
        if let Some(e) = end_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at <= ");
            qb.push_bind(e);
        }
        qb.push(" GROUP BY category");
        let rows: Vec<(String, i64)> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows.into_iter().collect())
    }

    pub async fn count_api_requests_by_account(
        &self,
        start_time: Option<&str>,
        end_time: Option<&str>,
    ) -> Result<HashMap<String, i64>> {
        self.flush_logs().await;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT account_name, COUNT(*) FROM api_request_logs WHERE 1 = 1",
        );
        if let Some(s) = start_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at >= ");
            qb.push_bind(s);
        }
        if let Some(e) = end_time.map(str::trim).filter(|s| !s.is_empty()) {
            qb.push(" AND created_at <= ");
            qb.push_bind(e);
        }
        qb.push(" GROUP BY account_name");
        let rows: Vec<(String, i64)> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows.into_iter().collect())
    }

    // -------------------------------------------------------------------------
    // Log Anomaly Throttle
    // -------------------------------------------------------------------------

    pub async fn evaluate_log_anomaly_throttle(
        &self,
        fingerprint: &str,
        category: &str,
        sample_title: &str,
        cooldown_secs: i64,
    ) -> Result<AnomalyThrottleDecision> {
        let fp_owned = normalize_log_anomaly_fingerprint(fingerprint);
        let fp = fp_owned.as_str();
        if fp.is_empty() {
            return Ok(AnomalyThrottleDecision {
                allow: true,
                suppressed_before: 0,
            });
        }
        let cat = category.trim().to_ascii_lowercase();
        let title: String = sample_title.trim().chars().take(200).collect();
        let cooldown = if cooldown_secs <= 0 {
            600
        } else {
            cooldown_secs
        };
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let cooldown_until_str = (now + ChronoDuration::seconds(cooldown)).to_rfc3339();

        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let existing: Option<LogAnomalyThrottleRow> =
                sqlx::query_as("SELECT * FROM log_anomaly_throttle WHERE fingerprint = ?")
                    .bind(fp)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;

            let decision = if let Some(rec) = existing {
                let in_cooldown = parse_compat_timestamp(&rec.cooldown_until)
                    .is_some_and(|until| now < until);
                if in_cooldown {
                    let next_suppressed = rec.suppressed_count + 1;
                    let next_title = if title.is_empty() {
                        rec.sample_title
                    } else {
                        title.clone()
                    };
                    sqlx::query(
                        r#"UPDATE log_anomaly_throttle
                           SET suppressed_count = ?, last_seen_at = ?, sample_title = ?, updated_at = ?
                           WHERE id = ?"#,
                    )
                    .bind(next_suppressed)
                    .bind(&now_str)
                    .bind(&next_title)
                    .bind(&now_str)
                    .bind(rec.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    AnomalyThrottleDecision {
                        allow: false,
                        suppressed_before: next_suppressed,
                    }
                } else {
                    sqlx::query(
                        r#"UPDATE log_anomaly_throttle
                           SET category = ?, sample_title = ?, suppressed_count = 0,
                               last_seen_at = ?, last_notified_at = ?, cooldown_until = ?, updated_at = ?
                           WHERE id = ?"#,
                    )
                    .bind(&cat)
                    .bind(&title)
                    .bind(&now_str)
                    .bind(&now_str)
                    .bind(&cooldown_until_str)
                    .bind(&now_str)
                    .bind(rec.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    AnomalyThrottleDecision {
                        allow: true,
                        suppressed_before: rec.suppressed_count,
                    }
                }
            } else {
                sqlx::query(
                    r#"INSERT INTO log_anomaly_throttle
                       (fingerprint, category, sample_title, suppressed_count,
                        first_seen_at, last_seen_at, last_notified_at, cooldown_until, updated_at)
                       VALUES (?, ?, ?, 0, ?, ?, ?, ?, ?)"#,
                )
                .bind(fp)
                .bind(&cat)
                .bind(&title)
                .bind(&now_str)
                .bind(&now_str)
                .bind(&now_str)
                .bind(&cooldown_until_str)
                .bind(&now_str)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                AnomalyThrottleDecision {
                    allow: true,
                    suppressed_before: 0,
                }
            };
            tx.commit().await.map_err(db_err)?;
            Ok(decision)
        })
        .await
    }

    /// Convenience wrapper that builds a normalized anomaly fingerprint via
    /// [`build_log_anomaly_fingerprint`] and evaluates persistent cooldown throttling.
    pub async fn evaluate_log_anomaly_for_message(
        &self,
        category: &str,
        action: &str,
        message: &str,
        cooldown_secs: i64,
    ) -> Result<AnomalyThrottleDecision> {
        let fp = build_log_anomaly_fingerprint(category, action, message);
        self.evaluate_log_anomaly_throttle(&fp, category, message, cooldown_secs)
            .await
    }

    pub async fn list_recent_log_anomaly_throttles(
        &self,
        limit: i64,
    ) -> Result<Vec<LogAnomalyThrottleRow>> {
        sqlx::query_as("SELECT * FROM log_anomaly_throttle ORDER BY last_seen_at DESC LIMIT ?")
            .bind(limit.clamp(1, 200))
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    // -------------------------------------------------------------------------
    // 24h Batched Historical Table Cleanup (Go cleanup.go + store.go:768-843)
    // -------------------------------------------------------------------------

    async fn delete_older_than_batched(
        &self,
        table: &str,
        pk_col: &str,
        time_col: &str,
        cutoff_iso: &str,
        extra_where: &str,
        batch_size: i64,
    ) -> Result<u64> {
        let batch_size = batch_size.max(1);
        // Compute a sargable index upper bound (+16h covers max UTC+14 offset and space-formatted
        // timestamps) so SQLite uses the B-tree index on `{time_col}` to skip recent rows while
        // still validating mixed-format boundary rows via `datetime(...)`.
        let upper_bound_iso = parse_compat_timestamp(cutoff_iso)
            .map(|dt| (dt + ChronoDuration::hours(16)).to_rfc3339())
            .unwrap_or_else(|| cutoff_iso.to_owned());
        let stmt = if extra_where.trim().is_empty() {
            format!(
                "DELETE FROM {table} WHERE {pk_col} IN (SELECT {pk_col} FROM {table} WHERE {time_col} > '' AND {time_col} < ? AND datetime({time_col}) IS NOT NULL AND datetime({time_col}) < datetime(?) LIMIT ?)"
            )
        } else {
            format!(
                "DELETE FROM {table} WHERE {pk_col} IN (SELECT {pk_col} FROM {table} WHERE {time_col} > '' AND {time_col} < ? AND datetime({time_col}) IS NOT NULL AND datetime({time_col}) < datetime(?) AND ({extra_where}) LIMIT ?)"
            )
        };

        let mut total = 0_u64;
        loop {
            let affected = with_busy_retry(|| {
                let sql = sqlx::AssertSqlSafe(stmt.clone());
                let upper = upper_bound_iso.clone();
                async move {
                    let res = sqlx::query(sql)
                        .bind(&upper)
                        .bind(cutoff_iso)
                        .bind(batch_size)
                        .execute(self.pool())
                        .await
                        .map_err(db_err)?;
                    Ok(res.rows_affected())
                }
            })
            .await?;
            total += affected;
            if (affected as i64) < batch_size {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(total)
    }

    /// Run periodic batched cleanup across all 14 historical tables and execute `PRAGMA optimize`.
    pub async fn run_cleanup(&self) -> Result<CleanupReport> {
        self.flush_logs().await;

        let now = Utc::now();
        let cutoff_7d = (now - ChronoDuration::days(7)).to_rfc3339();
        let cutoff_14d = (now - ChronoDuration::days(14)).to_rfc3339();
        let cutoff_30d = (now - ChronoDuration::days(30)).to_rfc3339();
        let cutoff_90d = (now - ChronoDuration::days(90)).to_rfc3339();

        let mut report = CleanupReport::default();

        macro_rules! clean_table {
            ($field:ident, $table:expr, $pk:expr, $col:expr, $cutoff:expr, $extra:expr) => {
                match self
                    .delete_older_than_batched($table, $pk, $col, &$cutoff, $extra, CLEANUP_BATCH_SIZE)
                    .await
                {
                    Ok(n) => {
                        report.$field = n;
                        report.total_deleted += n;
                    }
                    Err(err) => {
                        warn!(table = $table, error = %err, "periodic cleanup failed for table");
                        report.failed_tables += 1;
                        report.errors.push(format!("{}: {err}", $table));
                    }
                }
            };
        }

        clean_table!(
            system_logs,
            "system_logs",
            "id",
            "created_at",
            cutoff_30d,
            ""
        );
        clean_table!(
            api_request_logs,
            "api_request_logs",
            "id",
            "created_at",
            cutoff_30d,
            ""
        );
        clean_table!(
            transfer_logs,
            "transfer_logs",
            "id",
            "created_at",
            cutoff_90d,
            ""
        );
        clean_table!(
            upload_records,
            "upload_records",
            "id",
            "created_at",
            cutoff_90d,
            ""
        );
        clean_table!(
            strm_task_records,
            "strm_task_records",
            "id",
            "created_at",
            cutoff_90d,
            ""
        );
        clean_table!(
            strm_life_event_processed,
            "strm_life_event_processed",
            "id",
            "processed_at",
            cutoff_14d,
            ""
        );
        clean_table!(
            ip_location_cache,
            "ip_location_cache",
            "ip",
            "expires_at",
            cutoff_7d,
            ""
        );
        clean_table!(
            path_pickcode,
            "path_pickcode",
            "id",
            "updated_at",
            cutoff_30d,
            ""
        );
        clean_table!(
            emby_path_cache,
            "emby_path_cache",
            "id",
            "updated_at",
            cutoff_30d,
            ""
        );
        clean_table!(
            resource_candidates,
            "resource_candidates",
            "id",
            "created_at",
            cutoff_30d,
            ""
        );
        clean_table!(
            subscription_activities,
            "subscription_activities",
            "id",
            "created_at",
            cutoff_90d,
            ""
        );
        clean_table!(
            hexpool_transfer_logs,
            "hexpool_transfer_logs",
            "id",
            "created_at",
            cutoff_90d,
            ""
        );
        clean_table!(
            emby_playback_sessions,
            "emby_playback_sessions",
            "id",
            "ended_at",
            cutoff_90d,
            "ended_at IS NOT NULL"
        );
        clean_table!(
            emby_risk_events,
            "emby_risk_events",
            "id",
            "created_at",
            cutoff_90d,
            ""
        );

        if let Err(err) = sqlx::query("PRAGMA optimize").execute(self.pool()).await {
            warn!(error = %err, "PRAGMA optimize failed after cleanup");
            report.errors.push(format!("pragma_optimize: {err}"));
        }

        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    #[tokio::test]
    async fn system_and_api_log_search_escapes_sql_like_wildcards() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let now = Utc::now().to_rfc3339();

        // System logs: literal '%' and '_' and '\' vs wildcard lookalikes
        store
            .insert_system_logs_batch_timed(&[
                (
                    SystemLogEntry {
                        level: "info".into(),
                        category: "strm".into(),
                        message: "progress reached 100% done".into(),
                        metadata: String::new(),
                    },
                    now.clone(),
                ),
                (
                    SystemLogEntry {
                        level: "info".into(),
                        category: "strm".into(),
                        message: "progress reached 1000 items".into(),
                        metadata: String::new(),
                    },
                    now.clone(),
                ),
                (
                    SystemLogEntry {
                        level: "warn".into(),
                        category: "upload".into(),
                        message: "key foo_bar failed".into(),
                        metadata: String::new(),
                    },
                    now.clone(),
                ),
                (
                    SystemLogEntry {
                        level: "warn".into(),
                        category: "upload".into(),
                        message: "key fooXbar failed".into(),
                        metadata: String::new(),
                    },
                    now.clone(),
                ),
            ])
            .await
            .unwrap();

        let pct_page = store
            .query_system_logs(SystemLogQuery {
                search: Some("100%".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(pct_page.total, 1);
        assert_eq!(pct_page.entries.len(), 1);
        assert!(pct_page.entries[0].message.contains("100%"));

        let underscore_page = store
            .query_system_logs(SystemLogQuery {
                search: Some("foo_bar".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(underscore_page.total, 1);
        assert_eq!(underscore_page.entries.len(), 1);
        assert!(underscore_page.entries[0].message.contains("foo_bar"));

        // API request logs: literal '%' and '_' in url / error_msg
        let make_api = |url: &str, err: &str| ApiRequestLogEntry {
            event_type: "http".into(),
            category: "api".into(),
            method: "GET".into(),
            url: url.into(),
            status_code: 200,
            driver_type: "115".into(),
            account_name: "main".into(),
            duration_ms: 12,
            is_success: true,
            error_msg: err.into(),
            request_size: 0,
            response_size: 0,
            client_ip: "127.0.0.1".into(),
            extra: String::new(),
        };
        store
            .insert_api_request_log(&make_api("/api/files?q=50%25", "disk 50% full"))
            .await
            .unwrap();
        store
            .insert_api_request_log(&make_api("/api/files?q=5000", "disk 5000mb"))
            .await
            .unwrap();
        store
            .insert_api_request_log(&make_api("/api/v1/api_key", ""))
            .await
            .unwrap();
        store
            .insert_api_request_log(&make_api("/api/v1/apiXkey", ""))
            .await
            .unwrap();

        let (api_pct, api_pct_total) = store
            .query_api_request_logs(&ApiRequestLogQuery {
                search: Some("50%".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(api_pct_total, 1);
        assert_eq!(api_pct.len(), 1);
        assert!(api_pct[0].error_msg.contains("50%"));

        let (api_und, api_und_total) = store
            .query_api_request_logs(&ApiRequestLogQuery {
                search: Some("api_key".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(api_und_total, 1);
        assert_eq!(api_und.len(), 1);
        assert!(api_und[0].url.contains("api_key"));
    }

    #[tokio::test]
    async fn export_system_logs_in_utc_range_filters_window_and_excludes_playback_route() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("logs_range.db"))
            .await
            .unwrap();
        let store = Store::new(db.pool().clone());

        for (ts, level, cat, msg) in [
            ("2026-08-07T23:59:59Z", "warn", "strm", "before-window"),
            ("2026-08-08T00:00:01Z", "warn", "strm", "in-window-1"),
            (
                "2026-08-08T12:00:00Z",
                "info",
                "playback_route",
                "excluded-route",
            ),
            ("2026-08-09 18:30:00", "error", "organizer", "in-window-2"),
            ("2026-08-10T00:00:00Z", "error", "config", "after-window"),
        ] {
            sqlx::query(
                "INSERT INTO system_logs (level, category, message, metadata, created_at)
                 VALUES (?, ?, ?, '{}', ?)",
            )
            .bind(level)
            .bind(cat)
            .bind(msg)
            .bind(ts)
            .execute(db.pool())
            .await
            .unwrap();
        }

        let exported = store
            .export_system_logs_in_utc_range("2026-08-08", "2026-08-10", 100)
            .await
            .unwrap();
        assert_eq!(exported.len(), 2);
        assert_eq!(exported[0].message, "in-window-1");
        assert_eq!(exported[1].message, "in-window-2");
    }
}
