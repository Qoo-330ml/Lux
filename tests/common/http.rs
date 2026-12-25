//! Shared HTTP cookie and Emby ID helpers for integration test targets.
#![allow(dead_code)]

use reqwest::header::{HeaderMap, SET_COOKIE};

/// Extracts a named `Set-Cookie` value from response headers, returning `None` when absent.
pub fn cookie_value_opt(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            let (pair, _) = value.split_once(';')?;
            let (cookie_name, cookie_value) = pair.split_once('=')?;
            (cookie_name == name).then(|| cookie_value.to_owned())
        })
}

/// Extracts a required `Set-Cookie` value from response headers, panicking if missing.
pub fn cookie_value(headers: &HeaderMap, name: &str) -> String {
    cookie_value_opt(headers, name).expect("expected cookie")
}

/// Formats `lux_session` and `lux_csrf` response cookies as a `Cookie` request header.
pub fn cookie_pair(headers: &HeaderMap) -> String {
    format!(
        "lux_session={}; lux_csrf={}",
        cookie_value(headers, "lux_session"),
        cookie_value(headers, "lux_csrf")
    )
}

/// Formats a Lux item or library UUID using the public Emby u128 decimal encoding.
pub fn emby_public_id(id: &str) -> String {
    uuid::Uuid::parse_str(id)
        .map(|uuid| uuid.as_u128().to_string())
        .unwrap_or_else(|_| id.to_owned())
}
