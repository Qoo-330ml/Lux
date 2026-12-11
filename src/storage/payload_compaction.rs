use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const LOCAL_NFO_CACHE_SCHEMA_VERSION: u64 = 2;
const NFO_FINGERPRINT_BYTES: usize = 32;

/// True when a `media_streams.details_json` entry carries meaningful metadata rather than a
/// default/placeholder value (`null`, blank, `"N/A"`, `"0/0"` frame rates, `"None"` extended
/// video flags, or `false` boolean defaults).
pub(crate) fn is_meaningful_stream_detail(key: &str, value: &Value) -> bool {
    match value {
        Value::Null => return false,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("N/A") {
                return false;
            }
        }
        _ => {}
    }

    if key.eq_ignore_ascii_case("AverageFrameRate") || key.eq_ignore_ascii_case("RealFrameRate") {
        return !is_zero_frame_rate(value);
    }

    if (key.eq_ignore_ascii_case("ExtendedVideoType")
        || key.eq_ignore_ascii_case("ExtendedVideoSubType")
        || key.eq_ignore_ascii_case("ExtendedVideoSubTypeDescription"))
        && let Value::String(text) = value
        && text.trim().eq_ignore_ascii_case("None")
    {
        return false;
    }

    if key.eq_ignore_ascii_case("IsHearingImpaired") || key.eq_ignore_ascii_case("IsInterlaced") {
        return !is_false_flag(value);
    }

    true
}

fn is_zero_frame_rate(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_some_and(|rate| rate <= 0.0),
        Value::String(text) => {
            let trimmed = text.trim();
            if matches!(trimmed, "0" | "0.0" | "0/0" | "0/1") {
                return true;
            }
            if let Some((num, den)) = trimmed.split_once('/') {
                let num = num.trim().parse::<f64>().ok();
                let den = den.trim().parse::<f64>().ok();
                return matches!((num, den), (Some(n), Some(d)) if n <= 0.0 || d <= 0.0);
            }
            trimmed.parse::<f64>().ok().is_some_and(|rate| rate <= 0.0)
        }
        _ => false,
    }
}

fn is_false_flag(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => !*flag,
        Value::Number(number) => number.as_i64() == Some(0),
        Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no"
        ),
        _ => false,
    }
}

/// Strips redundant default/placeholder keys from a serialized `media_streams.details_json`
/// object. Returns `None` when the compacted object has no meaningful keys left (stored as SQL
/// `NULL`), or preserves non-object JSON verbatim so unusual inputs are never lost.
pub(crate) fn compact_stream_details_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return None;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return Some(trimmed.to_owned());
    };
    let compacted: BTreeMap<String, Value> = map
        .into_iter()
        .filter(|(key, value)| is_meaningful_stream_detail(key, value))
        .collect();
    if compacted.is_empty() {
        None
    } else {
        serde_json::to_string(&compacted).ok()
    }
}

fn prune_empty_json_fields(object: &mut Map<String, Value>) {
    object.retain(|_, value| match value {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
        _ => true,
    });
}

fn compact_fingerprint_field(object: &mut Map<String, Value>, key: &str) {
    let replacement = match object.get(key) {
        Some(Value::Null) => Some(None),
        Some(Value::Array(items)) if items.len() == NFO_FINGERPRINT_BYTES => {
            let mut hex = String::with_capacity(NFO_FINGERPRINT_BYTES * 2);
            let mut valid = true;
            for item in items {
                if let Some(byte) = item.as_u64().and_then(|v| u8::try_from(v).ok()) {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{byte:02x}");
                } else {
                    valid = false;
                    break;
                }
            }
            valid.then_some(Some(Value::String(hex)))
        }
        _ => None,
    };
    if let Some(next_value) = replacement {
        match next_value {
            Some(encoded) => {
                object.insert(key.to_owned(), encoded);
            }
            None => {
                object.remove(key);
            }
        }
    }
}

/// Re-encodes an existing `media_item_nfo_cache.json` payload into the compact representation
/// (hex fingerprints + omitted empty/null fields). Returns `Some(compacted)` only when valid and
/// strictly smaller than `json`, leaving unknown schema versions and malformed payloads untouched.
pub(crate) fn compact_local_nfo_cache_json(json: &str) -> Option<String> {
    let mut value = serde_json::from_str::<Value>(json).ok()?;
    let object = value.as_object_mut()?;
    if let Some(version) = object.get("schemaVersion") {
        if version.as_u64() != Some(LOCAL_NFO_CACHE_SCHEMA_VERSION) {
            return None;
        }
        compact_fingerprint_field(object, "semanticFingerprint");
        compact_fingerprint_field(object, "relationFingerprint");
        if let Some(details) = object.get_mut("details").and_then(Value::as_object_mut) {
            prune_empty_json_fields(details);
        }
    } else {
        prune_empty_json_fields(object);
    }
    let compacted = serde_json::to_string(&value).ok()?;
    (compacted.len() < json.len()).then_some(compacted)
}

/// Extracts the canonical lowercase provider key from a scraper plugin ID (e.g.
/// `"org.lux.tmdb"` -> `"tmdb"`).
pub(crate) fn provider_key_from_plugin_id(plugin_id: &str) -> String {
    plugin_id
        .trim()
        .rsplit(['.', ':', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Deterministic SHA-256 negative-cache key stored in `metadata_image_attempts.candidate_key`
/// when a provider reports no images for an item.
pub(crate) fn image_no_candidate_key(source: &str, image_type: &str, provider_id: &str) -> String {
    let material = format!("{source}\0{image_type}\0__NO_IMAGE__\0{provider_id}");
    Sha256::digest(material.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
