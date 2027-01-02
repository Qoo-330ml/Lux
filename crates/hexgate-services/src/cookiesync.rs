//! CookieCloud client, CryptoJS AES-256-CBC (`Salted__` + MD5 EVP_BytesToKey) decryptor,
//! 28-site built-in PT domain catalog, expired-cookie filtering, and automatic PT plugin
//! instance synchronization (`inst.token` + `user_agent`).
//!
//! Matches Go `internal/cookiesync/cookiecloud.go`, `pkg/vfsplugin/ptcatalog/catalog.go`,
//! and `internal/server/pt_cookie_sync.go` wire compatibility 1:1.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use aes::Aes256;
use base64::Engine as _;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use chrono::Utc;
use hexgate_core::config::PluginInstanceConfig;
use hexgate_core::{HexError, Result};
use md5::{Digest as _, Md5};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

type Aes256CbcDec = cbc::Decryptor<Aes256>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;

const OPENSSL_SALT_PREFIX: &[u8; 8] = b"Salted__";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CookieCloudItem {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub path: String,
    #[serde(default, rename = "expirationDate")]
    pub expiration_date: Option<f64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, rename = "httpOnly")]
    pub http_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CookieCloudPayload {
    #[serde(default)]
    pub cookie_data: BTreeMap<String, Vec<CookieCloudItem>>,
    #[serde(default)]
    pub local_storage_data: Value,
    #[serde(default)]
    pub update_time: String,
}

/// Built-in PT site metadata matching Go `pkg/vfsplugin/ptcatalog/catalog.go` (28 sites).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtSitePreset {
    pub id: String,
    pub name: String,
    /// `"nexusphp"` | `"mteam_api"`
    pub driver: String,
    /// `"cookie"` | `"apikey"`
    pub auth_type: String,
    pub base_url: String,
    pub domains: Vec<String>,
}

impl PtSitePreset {
    pub fn supports_cookie(&self) -> bool {
        self.auth_type.eq_ignore_ascii_case("cookie")
            && !self.driver.eq_ignore_ascii_case("mteam_api")
    }

    pub fn effective_domains(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in
            std::iter::once(self.base_url.as_str()).chain(self.domains.iter().map(String::as_str))
        {
            let h = normalize_host(raw);
            if !h.is_empty() && seen.insert(h.clone()) {
                out.push(h);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtCookieSyncReport {
    pub updated: usize,
    pub created: usize,
    #[serde(default)]
    pub unchanged: usize,
    pub skipped_api_key: usize,
    pub skipped_empty: usize,
    pub matched_sites: Vec<String>,
}

/// Return all 28 built-in PT site presets matching Go `ptcatalog.BuiltinPresets()`.
pub fn builtin_pt_site_catalog() -> Vec<PtSitePreset> {
    let nexus = |id: &str, name: &str, base_url: &str, domains: &[&str]| PtSitePreset {
        id: id.to_owned(),
        name: name.to_owned(),
        driver: "nexusphp".to_owned(),
        auth_type: "cookie".to_owned(),
        base_url: base_url.to_owned(),
        domains: domains.iter().map(|s| (*s).to_owned()).collect(),
    };

    vec![
        PtSitePreset {
            id: "mteam".into(),
            name: "M-Team (馒头)".into(),
            driver: "mteam_api".into(),
            auth_type: "apikey".into(),
            base_url: "https://kp.m-team.cc".into(),
            domains: vec![
                "kp.m-team.cc".into(),
                "tp.m-team.cc".into(),
                "zp.m-team.cc".into(),
                "xp.m-team.cc".into(),
                "m-team.cc".into(),
            ],
        },
        nexus("hdsky", "HDSky (天空)", "https://hdsky.me", &["hdsky.me"]),
        nexus(
            "chdbits",
            "CHDBits (彩虹岛)",
            "https://ptchdbits.co",
            &["ptchdbits.co", "chdbits.co", "chdbits.xyz"],
        ),
        nexus(
            "audiences",
            "Audiences (观众)",
            "https://audiences.me",
            &["audiences.me"],
        ),
        nexus(
            "ourbits",
            "OurBits (我堡)",
            "https://ourbits.club",
            &["ourbits.club"],
        ),
        nexus(
            "hdhome",
            "HDHome (家园)",
            "https://hdhome.org",
            &["hdhome.org", "www.hdhome.org"],
        ),
        nexus(
            "ssd",
            "SpringSunday (不可说)",
            "https://springsunday.net",
            &["springsunday.net"],
        ),
        nexus(
            "pter",
            "PTerClub (猫站)",
            "https://pterclub.net",
            &["pterclub.net", "pterclub.com"],
        ),
        nexus(
            "keepfrds",
            "KEEPFRDS (朋友)",
            "https://pt.keepfrds.com",
            &["pt.keepfrds.com"],
        ),
        nexus(
            "hhanclub",
            "HHanClub (憨憨)",
            "https://hhanclub.net",
            &["hhanclub.net", "hhanclub.top"],
        ),
        nexus(
            "ubits",
            "UBits (你堡)",
            "https://ubits.club",
            &["ubits.club"],
        ),
        nexus(
            "hddolby",
            "HDDolby (杜比)",
            "https://www.hddolby.com",
            &["www.hddolby.com", "hddolby.com"],
        ),
        nexus(
            "hdfans",
            "HDFans (红豆饭)",
            "https://hdfans.org",
            &["hdfans.org"],
        ),
        nexus("hdtime", "HDTime", "https://hdtime.org", &["hdtime.org"]),
        nexus(
            "hdarea",
            "HDArea (好大)",
            "https://hdarea.club",
            &["hdarea.club", "www.hdarea.co"],
        ),
        nexus(
            "hdvideo",
            "HDVideo",
            "https://hdvideo.one",
            &["hdvideo.one"],
        ),
        nexus(
            "pthome",
            "PTHome (铂金家)",
            "https://pthome.net",
            &["pthome.net", "www.pthome.net"],
        ),
        nexus(
            "pttime",
            "PTTime (时间)",
            "https://www.pttime.org",
            &["www.pttime.org", "pttime.org"],
        ),
        nexus("piggo", "PigGo (猪猪)", "https://piggo.me", &["piggo.me"]),
        nexus(
            "agsvpt",
            "AGSVPT (末日)",
            "https://www.agsvpt.com",
            &["www.agsvpt.com", "agsvpt.com", "pt.agsvpt.cn"],
        ),
        nexus(
            "soulvoice",
            "SoulVoice (聆音)",
            "https://pt.soulvoice.club",
            &["pt.soulvoice.club"],
        ),
        nexus(
            "nicept",
            "NicePT (老师)",
            "https://www.nicept.net",
            &["www.nicept.net", "nicept.net"],
        ),
        nexus(
            "tjupt",
            "TJUPT (北洋园)",
            "https://tjupt.org",
            &["tjupt.org", "www.tjupt.org"],
        ),
        nexus(
            "hares",
            "HaresClub (白兔)",
            "https://club.hares.top",
            &["club.hares.top"],
        ),
        nexus("zmpt", "ZMPt (织梦)", "https://zmpt.cc", &["zmpt.cc"]),
        nexus("carpt", "CarPT (车库)", "https://carpt.net", &["carpt.net"]),
        nexus(
            "redleaves",
            "RedLeaves (红叶)",
            "https://leaves.red",
            &["leaves.red"],
        ),
        nexus(
            "ttg",
            "TTG (听听歌)",
            "https://totheglory.im",
            &["totheglory.im"],
        ),
    ]
}

pub fn find_pt_preset_by_id(id: &str) -> Option<PtSitePreset> {
    let mut norm = id.trim().to_ascii_lowercase();
    if norm == "m-team" {
        norm = "mteam".to_owned();
    }
    builtin_pt_site_catalog().into_iter().find(|p| p.id == norm)
}

pub fn match_pt_preset_by_host(host_or_url: &str) -> Option<PtSitePreset> {
    let target = normalize_host(host_or_url);
    if target.is_empty() {
        return None;
    }
    for preset in builtin_pt_site_catalog() {
        for dom in preset.effective_domains() {
            if host_matches(&dom, &target) {
                return Some(preset);
            }
        }
    }
    None
}

/// Check whether `candidate_host` (e.g. `.hdhome.org` or `www.hdhome.org`) matches `site_host`
/// (exact, parent cookie domain suffix, or differing only by leading `www.`).
pub fn host_matches(site_host: &str, candidate_host: &str) -> bool {
    let sh = normalize_host(site_host);
    let ch = normalize_host(candidate_host);
    if sh.is_empty() || ch.is_empty() {
        return false;
    }
    if sh == ch {
        return true;
    }
    if sh.ends_with(&format!(".{ch}")) {
        return true;
    }
    sh.strip_prefix("www.").unwrap_or(&sh) == ch.strip_prefix("www.").unwrap_or(&ch)
}

/// Returns `true` if the cookie has a positive `expirationDate` strictly before `now_unix`.
pub fn is_cookie_expired(item: &CookieCloudItem, now_unix: f64) -> bool {
    item.expiration_date
        .is_some_and(|exp| exp > 0.0 && exp < now_unix)
}

/// Derive the 16-char CookieCloud passphrase: `hex(md5(format!("{uuid}-{password}")))[..16]`.
pub fn derive_cookiecloud_passphrase(uuid: &str, password: &str) -> String {
    let raw = format!("{}-{}", uuid.trim(), password);
    let digest = hex::encode(Md5::digest(raw.as_bytes()));
    digest[..16].to_owned()
}

/// OpenSSL `EVP_BytesToKey` with MD5 producing a 32-byte AES-256 key and 16-byte IV.
pub fn evp_bytes_to_key_md5(passphrase: &[u8], salt: &[u8]) -> ([u8; 32], [u8; 16]) {
    let mut derived = Vec::with_capacity(48);
    let mut prev: Vec<u8> = Vec::new();
    while derived.len() < 48 {
        let mut hasher = Md5::new();
        if !prev.is_empty() {
            hasher.update(&prev);
        }
        hasher.update(passphrase);
        hasher.update(salt);
        let block = hasher.finalize();
        prev.clear();
        prev.extend_from_slice(&block);
        derived.extend_from_slice(&block);
    }
    let mut key = [0u8; 32];
    let mut iv = [0u8; 16];
    key.copy_from_slice(&derived[0..32]);
    iv.copy_from_slice(&derived[32..48]);
    (key, iv)
}

/// Decrypt a base64-encoded CryptoJS AES-256-CBC `Salted__` CookieCloud payload.
pub fn decrypt_cookiecloud_payload(
    encrypted_b64: &str,
    uuid: &str,
    password: &str,
) -> Result<CookieCloudPayload> {
    let cleaned: String = encrypted_b64
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| HexError::Parse(format!("cookiecloud base64 decode failed: {e}")))?;
    if raw.len() <= 16 || &raw[..8] != OPENSSL_SALT_PREFIX {
        return Err(HexError::Parse(
            "cookiecloud payload missing OpenSSL Salted__ header".into(),
        ));
    }
    let salt = &raw[8..16];
    let ciphertext = &raw[16..];
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err(HexError::Parse(
            "cookiecloud ciphertext length is not a multiple of AES block size".into(),
        ));
    }

    let passphrase = derive_cookiecloud_passphrase(uuid, password);
    let (key, iv) = evp_bytes_to_key_md5(passphrase.as_bytes(), salt);
    let plaintext = Aes256CbcDec::new(&key.into(), &iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| {
            HexError::Auth("cookiecloud AES-256-CBC decryption failed (check uuid/password)".into())
        })?;
    serde_json::from_slice(&plaintext)
        .map_err(|e| HexError::Parse(format!("cookiecloud JSON parse failed: {e}")))
}

/// Encrypt a `CookieCloudPayload` into a CryptoJS-compatible `Salted__` base64 string.
pub fn encrypt_cookiecloud_payload(
    payload: &CookieCloudPayload,
    uuid: &str,
    password: &str,
) -> Result<String> {
    let mut salt = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    encrypt_cookiecloud_payload_with_salt(payload, uuid, password, &salt)
}

fn encrypt_cookiecloud_payload_with_salt(
    payload: &CookieCloudPayload,
    uuid: &str,
    password: &str,
    salt: &[u8; 8],
) -> Result<String> {
    let json = serde_json::to_vec(payload)
        .map_err(|e| HexError::Serialization(format!("serialize cookiecloud payload: {e}")))?;
    let passphrase = derive_cookiecloud_passphrase(uuid, password);
    let (key, iv) = evp_bytes_to_key_md5(passphrase.as_bytes(), salt);
    let ciphertext =
        Aes256CbcEnc::new(&key.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(&json);
    let mut out = Vec::with_capacity(16 + ciphertext.len());
    out.extend_from_slice(OPENSSL_SALT_PREFIX);
    out.extend_from_slice(salt);
    out.extend_from_slice(&ciphertext);
    Ok(base64::engine::general_purpose::STANDARD.encode(out))
}

/// Fetch and decrypt cookies from a CookieCloud server (`GET {base_url}/get/{uuid}`).
pub async fn fetch_cookiecloud(
    base_url: &str,
    uuid: &str,
    password: &str,
    proxy: Option<&str>,
) -> Result<CookieCloudPayload> {
    let base = base_url.trim().trim_end_matches('/');
    let uuid = uuid.trim();
    if base.is_empty() || uuid.is_empty() {
        return Err(HexError::Config(
            "cookiecloud_url and cookiecloud_uuid are required".into(),
        ));
    }

    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(20));
    if let Some(p) = proxy.map(str::trim).filter(|s| {
        !s.is_empty()
            && !s.eq_ignore_ascii_case("direct")
            && !s.eq_ignore_ascii_case("none")
            && !s.eq_ignore_ascii_case("off")
    }) {
        let proxy_obj =
            reqwest::Proxy::all(p).map_err(|e| HexError::Config(format!("invalid proxy: {e}")))?;
        builder = builder.proxy(proxy_obj);
    } else {
        builder = builder.no_proxy();
    }
    let http = builder
        .build()
        .map_err(|e| HexError::Network(format!("cookiecloud client init failed: {e}")))?;

    let url = format!("{base}/get/{}", urlencoding::encode(uuid));
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|e| HexError::Network(format!("cookiecloud request failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(HexError::Upstream {
            code: resp.status().as_u16() as i64,
            message: format!("cookiecloud returned HTTP {}", resp.status()),
        });
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| HexError::Parse(format!("cookiecloud response JSON error: {e}")))?;

    if let Some(encrypted) = body
        .get("encrypted")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return decrypt_cookiecloud_payload(encrypted, uuid, password);
    }
    if body.get("cookie_data").is_some() {
        return serde_json::from_value(body)
            .map_err(|e| HexError::Parse(format!("cookiecloud plain JSON parse failed: {e}")));
    }
    Err(HexError::Parse(
        "cookiecloud response contains neither 'encrypted' nor 'cookie_data'".into(),
    ))
}

/// Normalize a host or URL into a lowercase hostname without port or leading/trailing dots.
pub fn normalize_host(host_or_url: &str) -> String {
    let trimmed = host_or_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host_port = after_scheme.split('/').next().unwrap_or(after_scheme);
    let host = host_port.split(':').next().unwrap_or(host_port);
    host.trim_matches('.').to_ascii_lowercase()
}

/// Match all non-expired CookieCloud items applicable to `site_host_or_url`.
pub fn match_domain_cookies(
    payload: &CookieCloudPayload,
    site_host_or_url: &str,
) -> Vec<CookieCloudItem> {
    match_domains_cookies_at(
        payload,
        &[site_host_or_url.to_owned()],
        Utc::now().timestamp() as f64,
    )
}

/// Match all non-expired CookieCloud items applicable to any of `site_hosts` at `now_unix`.
pub fn match_domains_cookies_at(
    payload: &CookieCloudPayload,
    site_hosts: &[String],
    now_unix: f64,
) -> Vec<CookieCloudItem> {
    let targets: Vec<String> = site_hosts
        .iter()
        .map(|h| normalize_host(h))
        .filter(|h| !h.is_empty())
        .collect();
    if targets.is_empty() {
        return Vec::new();
    }
    let mut matched = Vec::new();
    for (bucket_domain, items) in &payload.cookie_data {
        let bucket_host = normalize_host(bucket_domain);
        for item in items {
            if item.name.trim().is_empty() || is_cookie_expired(item, now_unix) {
                continue;
            }
            let item_host = if !item.domain.trim().is_empty() {
                normalize_host(&item.domain)
            } else {
                bucket_host.clone()
            };
            if !item_host.is_empty() && targets.iter().any(|t| host_matches(t, &item_host)) {
                matched.push(item.clone());
            }
        }
    }
    matched
}

/// Serialize CookieCloud items into a standard HTTP `Cookie` header string (`k1=v1; k2=v2`),
/// filtering expired cookies (`expirationDate < now`) and deduplicating by cookie name
/// (preserving insertion order, later values win).
pub fn format_cookie_header(items: &[CookieCloudItem]) -> String {
    format_cookie_header_at(items, Utc::now().timestamp() as f64)
}

pub fn format_cookie_header_at(items: &[CookieCloudItem], now_unix: f64) -> String {
    let mut ordered: Vec<(String, String)> = Vec::new();
    for item in items {
        let name = item.name.trim();
        if name.is_empty() || is_cookie_expired(item, now_unix) {
            continue;
        }
        if let Some(existing) = ordered.iter_mut().find(|(k, _)| k == name) {
            existing.1 = item.value.clone();
        } else {
            ordered.push((name.to_owned(), item.value.clone()));
        }
    }
    ordered
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Synchronize decrypted CookieCloud cookies into `plugins.instances` PT entries:
/// - Matches existing `plugin_type == "pt"` instances by `extra["site_id"]` or `base_url` host.
/// - Optionally auto-creates new `PluginInstanceConfig` entries for matched Cookie-auth built-in
///   28-site PT presets (skipping API-key-only sites such as `mteam`).
/// - Writes the filtered Cookie header directly into **`inst.token`** (never `extra["cookie"]`,
///   and clears any legacy `extra["cookie"]` entry), fills `extra["user_agent"]` only when empty,
///   and increments `report.updated` / `report.matched_sites` only when an instance actually changes.
pub fn sync_cookies_to_pt_instances(
    instances: &mut Vec<PluginInstanceConfig>,
    payload: &CookieCloudPayload,
    auto_create: bool,
    user_agent: Option<&str>,
    now_unix: Option<f64>,
) -> PtCookieSyncReport {
    let now = now_unix.unwrap_or_else(|| Utc::now().timestamp() as f64);
    let ua = user_agent
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut report = PtCookieSyncReport::default();
    let mut handled_preset_ids: HashSet<String> = HashSet::new();

    // 1. Update existing PT plugin instances
    for inst in instances.iter_mut() {
        if !inst.plugin_type.trim().eq_ignore_ascii_case("pt") {
            continue;
        }
        let site_id = inst
            .extra
            .get("site_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let preset = site_id
            .as_deref()
            .and_then(find_pt_preset_by_id)
            .or_else(|| match_pt_preset_by_host(&inst.base_url));

        let preset_disallows_cookie = if let Some(ref p) = preset {
            handled_preset_ids.insert(p.id.clone());
            !p.supports_cookie()
        } else {
            false
        };
        if preset_disallows_cookie || is_api_key_pt_extra(inst) {
            report.skipped_api_key += 1;
            continue;
        }

        let mut hosts = Vec::new();
        if !inst.base_url.trim().is_empty() {
            hosts.push(inst.base_url.clone());
        }
        if let Some(ref p) = preset {
            hosts.extend(p.effective_domains());
        }
        let matched = match_domains_cookies_at(payload, &hosts, now);
        let header = format_cookie_header_at(&matched, now);
        if header.is_empty() {
            report.skipped_empty += 1;
            continue;
        }

        let token_changed = inst.token.trim() != header;
        let had_legacy_cookie = inst.extra.contains_key("cookie");
        let existing_ua_empty = inst
            .extra
            .get("user_agent")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_none_or(str::is_empty);
        let should_fill_ua = existing_ua_empty && ua.is_some();

        if !token_changed && !had_legacy_cookie && !should_fill_ua {
            report.unchanged += 1;
            continue;
        }

        if token_changed {
            inst.token = header;
        }
        if had_legacy_cookie {
            inst.extra.remove("cookie");
        }
        if should_fill_ua && let Some(ref ua_val) = ua {
            insert_extra_string(&mut inst.extra, "user_agent", ua_val);
        }
        report.updated += 1;
        report.matched_sites.push(
            preset
                .as_ref()
                .map(|p| p.id.clone())
                .or(site_id)
                .unwrap_or_else(|| inst.id.clone()),
        );
    }

    // 2. Optionally auto-create missing Cookie-auth PT instances from the 28-site built-in catalog
    if auto_create {
        for preset in builtin_pt_site_catalog() {
            if handled_preset_ids.contains(&preset.id) {
                continue;
            }
            if !preset.supports_cookie() {
                // Only count as skipped if cookies actually existed for its domains
                let any = match_domains_cookies_at(payload, &preset.effective_domains(), now);
                if !any.is_empty() {
                    report.skipped_api_key += 1;
                }
                continue;
            }
            let matched = match_domains_cookies_at(payload, &preset.effective_domains(), now);
            let header = format_cookie_header_at(&matched, now);
            if header.is_empty() {
                continue;
            }

            let mut inst = PluginInstanceConfig {
                id: format!("pt_{}", preset.id),
                plugin_type: "pt".into(),
                category: "source".into(),
                name: preset.name.clone(),
                enabled: true,
                base_url: preset.base_url.clone(),
                token: header,
                ..Default::default()
            };
            insert_extra_string(&mut inst.extra, "site_id", &preset.id);
            insert_extra_string(&mut inst.extra, "driver", &preset.driver);
            insert_extra_string(&mut inst.extra, "auth_type", &preset.auth_type);
            if let Some(ref ua_val) = ua {
                insert_extra_string(&mut inst.extra, "user_agent", ua_val);
            }
            instances.push(inst);
            handled_preset_ids.insert(preset.id.clone());
            report.created += 1;
            report.matched_sites.push(preset.id);
        }
    }

    report
}

fn is_api_key_pt_extra(inst: &PluginInstanceConfig) -> bool {
    let driver = inst
        .extra
        .get("driver")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if driver.eq_ignore_ascii_case("mteam_api") || driver.eq_ignore_ascii_case("torznab") {
        return true;
    }
    let auth_type = inst
        .extra
        .get("auth_type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    auth_type.eq_ignore_ascii_case("apikey")
        || auth_type.eq_ignore_ascii_case("api_key")
        || auth_type.eq_ignore_ascii_case("token")
}

fn insert_extra_string<V>(map: &mut BTreeMap<String, V>, key: &str, value: &str)
where
    V: serde::de::DeserializeOwned,
{
    if let Ok(v) = serde_json::from_value(Value::String(value.to_owned())) {
        map.insert(key.to_owned(), v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookiecloud_cryptojs_aes256cbc_roundtrip_and_domain_matching() {
        let mut cookie_data = BTreeMap::new();
        cookie_data.insert(
            "kp.m-team.cc".into(),
            vec![
                CookieCloudItem {
                    name: "c_secure_uid".into(),
                    value: "12345".into(),
                    domain: ".m-team.cc".into(),
                    ..Default::default()
                },
                CookieCloudItem {
                    name: "c_secure_pass".into(),
                    value: "deadbeef".into(),
                    domain: ".m-team.cc".into(),
                    ..Default::default()
                },
            ],
        );
        cookie_data.insert(
            "other.example.com".into(),
            vec![CookieCloudItem {
                name: "sid".into(),
                value: "ignored".into(),
                domain: "other.example.com".into(),
                ..Default::default()
            }],
        );
        let payload = CookieCloudPayload {
            cookie_data,
            local_storage_data: Value::Null,
            update_time: "2026-12-26T00:00:00Z".into(),
        };

        let salt = *b"12345678";
        let encrypted =
            encrypt_cookiecloud_payload_with_salt(&payload, "uuid-abc", "secret-pass", &salt)
                .unwrap();
        let decoded_raw = base64::engine::general_purpose::STANDARD
            .decode(&encrypted)
            .unwrap();
        assert_eq!(&decoded_raw[..8], b"Salted__");
        assert_eq!(&decoded_raw[8..16], &salt);

        let decrypted = decrypt_cookiecloud_payload(&encrypted, "uuid-abc", "secret-pass").unwrap();
        assert_eq!(decrypted.cookie_data.len(), 2);

        // Wrong password must fail cleanly
        assert!(decrypt_cookiecloud_payload(&encrypted, "uuid-abc", "wrong-pass").is_err());

        // Subdomain matching
        let items = match_domain_cookies(&decrypted, "https://api.m-team.cc/v1");
        assert_eq!(items.len(), 2);
        let header = format_cookie_header(&items);
        assert_eq!(header, "c_secure_uid=12345; c_secure_pass=deadbeef");
    }

    #[test]
    fn builtin_catalog_has_28_sites_and_filters_expired_cookies_into_inst_token() {
        assert_eq!(builtin_pt_site_catalog().len(), 28);
        assert_eq!(find_pt_preset_by_id("m-team").unwrap().id, "mteam");
        assert_eq!(
            match_pt_preset_by_host("https://chdbits.xyz/torrents.php")
                .unwrap()
                .id,
            "chdbits"
        );

        let mut cookie_data = BTreeMap::new();
        cookie_data.insert(
            "chdbits.co".into(),
            vec![
                CookieCloudItem {
                    name: "c_secure_uid".into(),
                    value: "alive".into(),
                    domain: ".chdbits.co".into(),
                    expiration_date: Some(2_000_000_000.0),
                    ..Default::default()
                },
                CookieCloudItem {
                    name: "expired_key".into(),
                    value: "dead".into(),
                    domain: ".chdbits.co".into(),
                    expiration_date: Some(1_000_000_000.0),
                    ..Default::default()
                },
            ],
        );
        cookie_data.insert(
            "kp.m-team.cc".into(),
            vec![CookieCloudItem {
                name: "mt_cookie".into(),
                value: "ignored_because_apikey".into(),
                domain: ".m-team.cc".into(),
                ..Default::default()
            }],
        );
        let payload = CookieCloudPayload {
            cookie_data,
            ..Default::default()
        };

        let mut instances = Vec::new();
        let report = sync_cookies_to_pt_instances(
            &mut instances,
            &payload,
            true,
            Some("Mozilla/5.0 CustomUA"),
            Some(1_700_000_000.0),
        );
        assert_eq!(report.created, 1);
        assert_eq!(report.skipped_api_key, 1);
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].token, "c_secure_uid=alive");
        assert!(!instances[0].extra.contains_key("cookie"));
        assert_eq!(
            instances[0]
                .extra
                .get("user_agent")
                .and_then(|v| v.as_str()),
            Some("Mozilla/5.0 CustomUA")
        );
    }

    #[test]
    fn wave26_d4_cookiesync_skips_non_preset_api_key_pt_instances() {
        let mut cookie_data = BTreeMap::new();
        for host in [
            "custom-mteam.example.com",
            "custom-torznab.example.com",
            "custom-apikey1.example.com",
            "custom-apikey2.example.com",
            "custom-token.example.com",
            "custom-cookie.example.com",
        ] {
            cookie_data.insert(
                host.to_owned(),
                vec![CookieCloudItem {
                    name: "c_secure_uid".into(),
                    value: "synced_val".into(),
                    domain: format!(".{host}"),
                    ..Default::default()
                }],
            );
        }
        let payload = CookieCloudPayload {
            cookie_data,
            ..Default::default()
        };

        let make_inst =
            |id: &str, url: &str, token: &str, driver: Option<&str>, auth: Option<&str>| {
                let mut inst = PluginInstanceConfig {
                    id: id.into(),
                    plugin_type: "pt".into(),
                    base_url: url.into(),
                    token: token.into(),
                    ..Default::default()
                };
                if let Some(d) = driver {
                    insert_extra_string(&mut inst.extra, "driver", d);
                }
                if let Some(a) = auth {
                    insert_extra_string(&mut inst.extra, "auth_type", a);
                }
                inst
            };

        let mut instances = vec![
            make_inst(
                "pt_custom_mteam",
                "https://custom-mteam.example.com",
                "keep-mteam-key",
                Some(" mteam_api "),
                None,
            ),
            make_inst(
                "pt_custom_torznab",
                "https://custom-torznab.example.com",
                "keep-torznab-key",
                Some("Torznab"),
                None,
            ),
            make_inst(
                "pt_custom_api_key",
                "https://custom-apikey1.example.com",
                "keep-api-key",
                None,
                Some(" api_key "),
            ),
            make_inst(
                "pt_custom_apikey",
                "https://custom-apikey2.example.com",
                "keep-apikey",
                None,
                Some("APIKEY"),
            ),
            make_inst(
                "pt_custom_token",
                "https://custom-token.example.com",
                "keep-token",
                None,
                Some("Token"),
            ),
            make_inst(
                "pt_custom_cookie",
                "https://custom-cookie.example.com",
                "old-cookie",
                Some("nexusphp"),
                Some("cookie"),
            ),
        ];

        let report = sync_cookies_to_pt_instances(
            &mut instances,
            &payload,
            false,
            None,
            Some(1_700_000_000.0),
        );

        assert_eq!(report.skipped_api_key, 5);
        assert_eq!(report.updated, 1);
        assert_eq!(instances[0].token, "keep-mteam-key");
        assert_eq!(instances[1].token, "keep-torznab-key");
        assert_eq!(instances[2].token, "keep-api-key");
        assert_eq!(instances[3].token, "keep-apikey");
        assert_eq!(instances[4].token, "keep-token");
        assert_eq!(instances[5].token, "c_secure_uid=synced_val");
    }

    #[tokio::test]
    async fn wave26_d2_fetch_cookiecloud_accepts_direct_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut cookie_data = BTreeMap::new();
        cookie_data.insert(
            "chdbits.co".into(),
            vec![CookieCloudItem {
                name: "uid".into(),
                value: "ok".into(),
                domain: ".chdbits.co".into(),
                ..Default::default()
            }],
        );
        let payload = CookieCloudPayload {
            cookie_data,
            ..Default::default()
        };
        let encrypted = encrypt_cookiecloud_payload(&payload, "test-uuid", "secret").unwrap();
        let body = serde_json::json!({ "encrypted": encrypted }).to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let body_clone = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_clone.len(),
                        body_clone
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let base_url = format!("http://{addr}");
        for proxy_opt in [
            Some("direct"),
            Some(" DIRECT "),
            Some("none"),
            Some("off"),
            Some(""),
            None,
        ] {
            let fetched = fetch_cookiecloud(&base_url, "test-uuid", "secret", proxy_opt)
                .await
                .unwrap_or_else(|e| panic!("proxy={proxy_opt:?} failed: {e}"));
            assert_eq!(fetched.cookie_data.len(), 1);
            assert_eq!(fetched.cookie_data["chdbits.co"][0].value, "ok");
        }

        server.abort();
    }

    #[test]
    fn wave27_d4_cookiesync_skips_unchanged_and_tracks_real_updates_only() {
        let make_payload = |cookie_val: &str| {
            let mut cookie_data = BTreeMap::new();
            cookie_data.insert(
                "chdbits.co".into(),
                vec![CookieCloudItem {
                    name: "c_secure_uid".into(),
                    value: cookie_val.into(),
                    domain: ".chdbits.co".into(),
                    expiration_date: Some(2_000_000_000.0),
                    ..Default::default()
                }],
            );
            CookieCloudPayload {
                cookie_data,
                ..Default::default()
            }
        };

        let payload_v1 = make_payload("alive_v1");
        let mut instances = Vec::new();

        // Round 1: auto-create new PT instance with initial Cookie + UA
        let r1 = sync_cookies_to_pt_instances(
            &mut instances,
            &payload_v1,
            true,
            Some("Mozilla/5.0 FirstUA"),
            Some(1_700_000_000.0),
        );
        assert_eq!(r1.created, 1);
        assert_eq!(r1.updated, 0);
        assert_eq!(r1.unchanged, 0);
        assert_eq!(r1.matched_sites, vec!["chdbits"]);
        assert_eq!(instances[0].token, "c_secure_uid=alive_v1");
        assert_eq!(
            instances[0]
                .extra
                .get("user_agent")
                .and_then(|v| v.as_str()),
            Some("Mozilla/5.0 FirstUA")
        );

        // Round 2: identical Cookie (even with a different non-empty UA) MUST report 0 updates
        // and preserve the existing non-empty user_agent (matching Go pt_cookie_sync.go:422).
        let r2 = sync_cookies_to_pt_instances(
            &mut instances,
            &payload_v1,
            true,
            Some("Mozilla/5.0 DifferentUA"),
            Some(1_700_000_000.0),
        );
        assert_eq!(r2.created, 0);
        assert_eq!(r2.updated, 0);
        assert_eq!(r2.unchanged, 1);
        assert!(r2.matched_sites.is_empty());
        assert_eq!(
            instances[0]
                .extra
                .get("user_agent")
                .and_then(|v| v.as_str()),
            Some("Mozilla/5.0 FirstUA")
        );

        // Round 3: legacy extra["cookie"] present while token already matches -> cleans key & counts update
        insert_extra_string(&mut instances[0].extra, "cookie", "legacy_cookie=1");
        let r3 = sync_cookies_to_pt_instances(
            &mut instances,
            &payload_v1,
            false,
            Some("Mozilla/5.0 DifferentUA"),
            Some(1_700_000_000.0),
        );
        assert_eq!(r3.created, 0);
        assert_eq!(r3.updated, 1);
        assert_eq!(r3.unchanged, 0);
        assert_eq!(r3.matched_sites, vec!["chdbits"]);
        assert!(!instances[0].extra.contains_key("cookie"));

        // Round 4: empty user_agent is filled once when sync provides non-empty UA
        instances[0].extra.remove("user_agent");
        let r4 = sync_cookies_to_pt_instances(
            &mut instances,
            &payload_v1,
            false,
            Some("Mozilla/5.0 FilledUA"),
            Some(1_700_000_000.0),
        );
        assert_eq!(r4.created, 0);
        assert_eq!(r4.updated, 1);
        assert_eq!(r4.unchanged, 0);
        assert_eq!(
            instances[0]
                .extra
                .get("user_agent")
                .and_then(|v| v.as_str()),
            Some("Mozilla/5.0 FilledUA")
        );

        // Round 5: Cookie changes -> updates token, preserves existing non-empty UA, counts 1 update
        let payload_v2 = make_payload("alive_v2");
        let r5 = sync_cookies_to_pt_instances(
            &mut instances,
            &payload_v2,
            false,
            Some("Mozilla/5.0 IgnoredUA"),
            Some(1_700_000_000.0),
        );
        assert_eq!(r5.created, 0);
        assert_eq!(r5.updated, 1);
        assert_eq!(r5.unchanged, 0);
        assert_eq!(r5.matched_sites, vec!["chdbits"]);
        assert_eq!(instances[0].token, "c_secure_uid=alive_v2");
        assert_eq!(
            instances[0]
                .extra
                .get("user_agent")
                .and_then(|v| v.as_str()),
            Some("Mozilla/5.0 FilledUA")
        );
    }
}
