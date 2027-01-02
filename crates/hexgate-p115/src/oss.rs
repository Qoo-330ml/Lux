use std::collections::BTreeMap;
use std::future::Future;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use chrono::Utc;
use futures_util::stream::{self, StreamExt};
use hexgate_core::vfs::VfsFile;
use hexgate_core::{HexError, Result};
use hmac::{Hmac, Mac};
use md5::{Digest as _, Md5};
use parking_lot::RwLock;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, DATE, HeaderMap, HeaderName, HeaderValue, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::Sha1;

const OSS_MULTIPART_CONCURRENCY: usize = 3;

#[cfg(unix)]
fn read_file_chunk_at(file: &std::fs::File, offset: u64, size: usize) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; size];
    file.read_exact_at(&mut buf, offset)?;
    Ok(buf)
}

#[cfg(not(unix))]
fn read_file_chunk_at(
    file: &parking_lot::Mutex<std::fs::File>,
    offset: u64,
    size: usize,
) -> std::io::Result<Vec<u8>> {
    let mut guard = file.lock();
    guard.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; size];
    guard.read_exact(&mut buf)?;
    Ok(buf)
}

type HmacSha1 = Hmac<Sha1>;

pub const OSS_DEFAULT_ENDPOINT: &str = "oss-cn-shenzhen.aliyuncs.com";
pub const OSS_INTERNAL_DEFAULT_ENDPOINT: &str = "oss-cn-shenzhen-internal.aliyuncs.com";
pub const API_UPLOAD_INFO_V2: &str = "https://proapi.115.com/app/2.0/u/uploadinfo";
pub const OSS_USER_AGENT: &str = "aliyun-sdk-android/2.9.1";
pub const OSS_SECURITY_TOKEN_HEADER: &str = "x-oss-security-token";
pub const OSS_MULTIPART_THRESHOLD: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
pub const OSS_DEFAULT_PART_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB
pub const OSS_ENDPOINT_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const OSS_MAX_PARTS: u64 = 10_000;

/// Default backoff delays when verifying cloud state after Aliyun OSS HTTP 203 CallbackFailed.
pub const CALLBACK_203_RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(2),
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(4),
    Duration::from_secs(5),
];

#[derive(Debug, Clone)]
pub struct OssCredentials {
    pub access_key_id: String,
    pub access_key_secret: String,
    pub security_token: String,
}

#[derive(Debug, Clone)]
pub struct OssUploadParams {
    pub bucket: String,
    pub object: String,
    pub callback: String,
    pub callback_var: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartChunk {
    pub part_number: usize,
    pub offset: u64,
    pub size: u64,
}

/// Dynamically discovered 115 OSS upload endpoint and optional STS token URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedOssEndpoint {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get_token_url: Option<String>,
    pub dynamic: bool,
}

/// Thread-safe TTL cache for dynamically resolved 115 OSS upload endpoints.
#[derive(Debug)]
pub struct DynamicOssEndpointCache {
    ttl: Duration,
    cached: RwLock<Option<(ResolvedOssEndpoint, Instant)>>,
}

impl Default for DynamicOssEndpointCache {
    fn default() -> Self {
        Self::new(OSS_ENDPOINT_CACHE_TTL)
    }
}

impl DynamicOssEndpointCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl: ttl.max(Duration::from_secs(1)),
            cached: RwLock::new(None),
        }
    }

    pub fn get(&self) -> Option<ResolvedOssEndpoint> {
        let now = Instant::now();
        let guard = self.cached.read();
        if let Some((ref ep, exp)) = *guard
            && now < exp
        {
            return Some(ep.clone());
        }
        None
    }

    pub fn set(&self, endpoint: ResolvedOssEndpoint) {
        *self.cached.write() = Some((endpoint, Instant::now() + self.ttl));
    }

    pub fn clear(&self) {
        *self.cached.write() = None;
    }
}

/// Normalize a raw OSS endpoint returned by 115 `/app/2.0/u/uploadinfo` or `getuploadinfo.php`.
/// Strips URL scheme and trailing slashes, and appends `-internal` before `.aliyuncs.com` when
/// `use_internal` is enabled.
pub fn normalize_oss_endpoint(raw: &str, use_internal: bool) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    // Drop any accidental path segment after host[:port]
    let host = cleaned.split('/').next().unwrap_or("").trim();
    if host.is_empty() {
        return None;
    }
    if use_internal
        && !host.contains("-internal.aliyuncs.com")
        && let Some(idx) = host.find(".aliyuncs.com")
    {
        return Some(format!("{}-internal{}", &host[..idx], &host[idx..]));
    }
    Some(host.to_owned())
}

/// Parse an OSS endpoint & optional `gettokenurl` from 115 uploadinfo / getuploadinfo JSON.
pub fn parse_upload_endpoint_json(json: &Value, use_internal: bool) -> Option<ResolvedOssEndpoint> {
    let extract_str = |obj: &Value, keys: &[&str]| -> Option<String> {
        for &k in keys {
            if let Some(s) = obj.get(k).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_owned());
                }
            }
        }
        None
    };

    let data_obj = json.get("data").filter(|v| v.is_object());
    let raw_ep = extract_str(json, &["endpoint", "oss_endpoint"])
        .or_else(|| data_obj.and_then(|d| extract_str(d, &["endpoint", "oss_endpoint"])))?;
    let endpoint = normalize_oss_endpoint(&raw_ep, use_internal)?;
    let get_token_url = extract_str(json, &["gettokenurl", "get_token_url"])
        .or_else(|| data_obj.and_then(|d| extract_str(d, &["gettokenurl", "get_token_url"])));

    Some(ResolvedOssEndpoint {
        endpoint,
        get_token_url,
        dynamic: true,
    })
}

/// Parsed response from Aliyun OSS PutObject / CompleteMultipartUpload callback.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OssUploadResult {
    pub status: u16,
    pub callback_failed: bool,
    pub raw_body: String,
    pub file_id: String,
    pub pick_code: String,
    pub sha1: String,
    pub file_name: String,
    pub file_size: i64,
    pub recovered_from_203: bool,
}

impl OssUploadResult {
    /// Returns true if the callback body itself already confirmed file creation in 115.
    pub fn has_confirmed_file(&self) -> bool {
        !self.pick_code.trim().is_empty() || !self.file_id.trim().is_empty()
    }
}

/// Parse a 115 callback JSON payload (either HTTP 200 or embedded inside an HTTP 203 body).
pub fn parse_oss_callback_body(status: u16, body: &str) -> OssUploadResult {
    let mut out = OssUploadResult {
        status,
        callback_failed: is_oss_callback_failed(status, body),
        raw_body: body.to_owned(),
        ..Default::default()
    };

    let trimmed = body.trim();
    if trimmed.is_empty() {
        return out;
    }

    // Attempt direct JSON parse, or extract embedded JSON object inside XML `<Message>...</Message>`
    // if OSS wrapped the 115 callback JSON in a CallbackFailed XML error envelope.
    let parsed_json: Option<Value> = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        let start = trimmed.find('{')?;
        let end = trimmed.rfind('}')?;
        if end > start {
            serde_json::from_str::<Value>(&trimmed[start..=end]).ok()
        } else {
            None
        }
    });

    if let Some(json) = parsed_json {
        let state_ok = json
            .get("state")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                Value::String(s) => s == "true" || s == "1",
                _ => false,
            })
            .unwrap_or(false);

        let data = json.get("data").filter(|v| v.is_object()).unwrap_or(&json);
        let pick_code =
            json_string_field(data, &["pick_code", "pickcode", "pc"]).unwrap_or_default();
        let file_id = json_string_field(data, &["file_id", "fid"]).unwrap_or_default();
        let sha1 = json_string_field(data, &["sha1", "sha"]).unwrap_or_default();
        let file_name = json_string_field(data, &["file_name", "name", "n"]).unwrap_or_default();
        let file_size = json_i64_field(data, &["file_size", "size", "s"]).unwrap_or(0);

        if state_ok || !pick_code.is_empty() || !file_id.is_empty() {
            out.file_id = file_id;
            out.pick_code = pick_code;
            out.sha1 = sha1;
            out.file_name = file_name;
            out.file_size = file_size;
            if out.callback_failed && out.has_confirmed_file() {
                out.recovered_from_203 = true;
            }
        }
    }
    out
}

/// Parse and validate a 2xx OSS callback response.
///
/// For HTTP 203 (`CallbackFailed`), returns `Ok(res)` with `callback_failed = true` so callers can
/// run 203 directory recovery. For non-203 2xx responses (e.g. HTTP 200 where OSS forwards 115's
/// callback JSON body verbatim), explicit 115 callback failures (`state == false` or non-zero
/// `code`/`errno`/`errcode` without confirmed `file_id`/`pick_code`) are converted into `Err`.
pub fn validate_oss_callback_response(status: u16, body: &str) -> Result<OssUploadResult> {
    let res = parse_oss_callback_body(status, body);
    if status == 203 || res.callback_failed {
        return Ok(res);
    }

    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(res);
    }

    if let Ok(json) = serde_json::from_str::<Value>(trimmed)
        && json.is_object()
    {
        let explicit_state = json.get("state").map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            Value::String(s) => s == "true" || s == "1",
            _ => false,
        });
        let code = json_i64_field(&json, &["code", "errno", "errcode", "statuscode"]).unwrap_or(0);
        let msg = json_string_field(&json, &["message", "msg", "error", "statusmsg"])
            .unwrap_or_else(|| trimmed.to_owned());

        let rejected = matches!(explicit_state, Some(false))
            || (explicit_state != Some(true) && code != 0 && !res.has_confirmed_file());
        if rejected {
            if matches!(
                code,
                99 | 990001 | 40101017 | 40101030 | 40101032 | 40101035 | 40101037 | 40101038
            ) {
                return Err(HexError::Auth(format!(
                    "115 OSS callback auth error ({code}): {msg}"
                )));
            }
            if matches!(code, 405 | 429 | 911) {
                return Err(HexError::RiskBlocked(format!(
                    "115 OSS callback risk/rate error ({code}): {msg}"
                )));
            }
            return Err(HexError::Upstream {
                code: if code != 0 { code } else { status as i64 },
                message: format!("115 OSS callback rejected upload ({code}): {msg}"),
            });
        }
    }

    Ok(res)
}

fn json_string_field(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(val) = v.get(k) {
            match val {
                Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_owned()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn json_i64_field(v: &Value, keys: &[&str]) -> Option<i64> {
    for &k in keys {
        if let Some(val) = v.get(k) {
            match val {
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        return Some(i);
                    }
                    if let Some(f) = n.as_f64() {
                        return Some(f as i64);
                    }
                }
                Value::String(s) => {
                    if let Ok(i) = s.trim().parse::<i64>() {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Plan sequential multipart chunks respecting Aliyun OSS's 10,000-part limit.
pub fn plan_multipart_chunks(
    file_size: u64,
    preferred_part_size: u64,
) -> Result<Vec<MultipartChunk>> {
    if file_size == 0 {
        return Ok(vec![MultipartChunk {
            part_number: 1,
            offset: 0,
            size: 0,
        }]);
    }
    let min_part = file_size.div_ceil(OSS_MAX_PARTS).max(100 * 1024);
    let part_size = preferred_part_size.max(min_part);
    let mut chunks = Vec::new();
    let mut offset = 0u64;
    let mut part_number = 1usize;
    while offset < file_size {
        let size = (file_size - offset).min(part_size);
        chunks.push(MultipartChunk {
            part_number,
            offset,
            size,
        });
        offset += size;
        part_number += 1;
    }
    Ok(chunks)
}

/// Compute Aliyun OSS v1 Authorization header (`OSS <AccessKeyId>:<Signature>`).
pub fn sign_oss_v1(
    creds: &OssCredentials,
    method: &str,
    content_md5: &str,
    content_type: &str,
    date: &str,
    oss_headers: &BTreeMap<String, String>,
    canonicalized_resource: &str,
) -> Result<String> {
    let mut string_to_sign = format!("{method}\n{content_md5}\n{content_type}\n{date}\n");
    for (k, v) in oss_headers {
        string_to_sign.push_str(&k.to_ascii_lowercase());
        string_to_sign.push(':');
        string_to_sign.push_str(v.trim());
        string_to_sign.push('\n');
    }
    string_to_sign.push_str(canonicalized_resource);

    let mut mac = HmacSha1::new_from_slice(creds.access_key_secret.as_bytes())
        .map_err(|e| HexError::Crypto(format!("invalid OSS HMAC key: {e}")))?;
    mac.update(string_to_sign.as_bytes());
    let sig = STANDARD.encode(mac.finalize().into_bytes());
    Ok(format!("OSS {}:{sig}", creds.access_key_id))
}

fn rfc1123_now() -> String {
    Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

pub fn encode_oss_object_path(object: &str) -> String {
    object
        .split('/')
        .map(|seg| urlencoding::encode(seg).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Returns true if an HTTP status/body corresponds to Aliyun OSS HTTP 203 CallbackFailed
/// (object uploaded successfully, only 115 callback timed out/failed).
pub fn is_oss_callback_failed(status: u16, body: &str) -> bool {
    status == 203 || body.contains("CallbackFailed")
}

/// Returns true if a `HexError` represents an Aliyun OSS HTTP 203 CallbackFailed error.
pub fn is_oss_203_error(err: &HexError) -> bool {
    if matches!(err, HexError::Upstream { code: 203, .. }) {
        return true;
    }
    let msg = err.to_string();
    msg.contains("CallbackFailed") || msg.contains("StatusCode=203")
}

/// Returns true only when an OSS failure looks like STS credential expiration/auth rejection,
/// so transient network hiccups do not needlessly burn 115 `gettoken.php` requests.
pub fn is_oss_auth_expired_error(err: &HexError) -> bool {
    if matches!(err, HexError::Upstream { code: 403, .. }) {
        return true;
    }
    let msg = err.to_string();
    msg.contains("SecurityTokenExpired")
        || msg.contains("InvalidAccessKeyId")
        || msg.contains("InvalidSecurityToken")
        || msg.contains("SignatureDoesNotMatch")
        || msg.contains("AccessDenied")
}

/// Match an uploaded file in a target 115 directory listing (exact 1:1 port of Go `matchUploadedCloudFile`).
/// Rejects same-name files whose SHA-1 or size conflict with the uploaded local file.
pub fn match_uploaded_cloud_file(
    files: &[VfsFile],
    expected_sha1: &str,
    expected_name: &str,
    expected_size: i64,
) -> Option<VfsFile> {
    let sha1 = expected_sha1.trim();
    if !sha1.is_empty() {
        for f in files {
            if f.is_dir {
                continue;
            }
            if f.sha1.trim().eq_ignore_ascii_case(sha1) {
                if expected_size > 0 && f.size > 0 && f.size != expected_size {
                    continue;
                }
                return Some(f.clone());
            }
        }
    }
    let name = expected_name.trim();
    if !name.is_empty() {
        for f in files {
            if f.is_dir || f.name != name {
                continue;
            }
            if !sha1.is_empty()
                && !f.sha1.trim().is_empty()
                && !f.sha1.trim().eq_ignore_ascii_case(sha1)
            {
                continue;
            }
            if expected_size > 0 && f.size > 0 && f.size != expected_size {
                continue;
            }
            return Some(f.clone());
        }
    }
    None
}

/// Recover from Aliyun OSS HTTP 203 CallbackFailed by checking the target directory with
/// bounded backoff retries until the uploaded object becomes visible in 115.
/// Stops immediately on auth/risk/rate-limit errors so WAF cooldowns are always respected.
pub async fn recover_oss_203_upload<F, Fut>(
    expected_sha1: &str,
    expected_name: &str,
    expected_size: i64,
    retry_delays: &[Duration],
    mut list_dir_fn: F,
) -> Result<Option<VfsFile>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<VfsFile>>>,
{
    let delays = if retry_delays.is_empty() {
        CALLBACK_203_RETRY_DELAYS
    } else {
        retry_delays
    };
    for delay in delays {
        if !delay.is_zero() {
            tokio::time::sleep(*delay).await;
        }
        match list_dir_fn().await {
            Ok(files) => {
                if let Some(matched) =
                    match_uploaded_cloud_file(&files, expected_sha1, expected_name, expected_size)
                {
                    return Ok(Some(matched));
                }
            }
            Err(err)
                if err.is_auth()
                    || err.is_rate_limited_or_risk()
                    || matches!(
                        err,
                        HexError::RateLimitCooldown { .. } | HexError::DailyBudgetExceeded { .. }
                    ) =>
            {
                return Err(err);
            }
            Err(_) => {
                // Transient verification error; continue remaining backoff attempts.
            }
        }
    }
    Ok(None)
}

fn parse_oss_header_value(val: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(val).map_err(|e| HexError::Upstream {
        code: 0,
        message: format!("invalid OSS header: {e}"),
    })
}

fn parse_oss_header_name(name: &str) -> Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|e| HexError::Upstream {
        code: 0,
        message: format!("invalid OSS header name: {e}"),
    })
}

/// Pure-Rust Aliyun OSS uploader tailored for 115 Cloud (`PutObject` + `Sequential Multipart` + `Callback`).
pub struct OssUploader {
    client: reqwest::Client,
    endpoint: String,
    custom_base_url: Option<String>,
}

impl OssUploader {
    pub fn new(client: reqwest::Client, endpoint: impl Into<String>) -> Self {
        let ep = endpoint.into();
        let cleaned =
            normalize_oss_endpoint(&ep, false).unwrap_or_else(|| OSS_DEFAULT_ENDPOINT.to_owned());
        Self {
            client,
            endpoint: cleaned,
            custom_base_url: None,
        }
    }

    /// Construct an `OssUploader` targeting an explicit HTTP/HTTPS base URL (path-style),
    /// useful for mock HTTP tests or custom OSS reverse proxies.
    pub fn new_with_base_url(client: reqwest::Client, base_url: impl Into<String>) -> Self {
        let raw = base_url.into().trim().trim_end_matches('/').to_owned();
        let ep =
            normalize_oss_endpoint(&raw, false).unwrap_or_else(|| OSS_DEFAULT_ENDPOINT.to_owned());
        Self {
            client,
            endpoint: ep,
            custom_base_url: Some(raw),
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn object_url(&self, bucket: &str, object: &str) -> String {
        if let Some(ref base) = self.custom_base_url {
            return format!(
                "{}/{}/{}",
                base,
                urlencoding::encode(bucket),
                encode_oss_object_path(object)
            );
        }
        format!(
            "https://{}.{}/{}",
            bucket,
            self.endpoint,
            encode_oss_object_path(object)
        )
    }

    /// Single-shot PutObject (used for files <= 4 GiB) with 115 callback headers and Content-MD5.
    pub async fn put_object(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        body: Vec<u8>,
    ) -> Result<String> {
        let res = self.put_object_checked(creds, params, body).await?;
        if res.callback_failed && !res.recovered_from_203 {
            return Err(HexError::Upstream {
                code: 203,
                message: format!("OSS CallbackFailed (203): {}", res.raw_body),
            });
        }
        Ok(res.raw_body)
    }

    /// Single-shot PutObject that returns structured `OssUploadResult`, preserving HTTP 203
    /// callback payloads for caller-side recovery instead of discarding them.
    pub async fn put_object_checked(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        body: Vec<u8>,
    ) -> Result<OssUploadResult> {
        let md5_b64 = STANDARD.encode(Md5::digest(&body));
        let date = rfc1123_now();
        let content_type = "application/octet-stream";

        let mut oss_headers = BTreeMap::new();
        oss_headers.insert(
            OSS_SECURITY_TOKEN_HEADER.to_owned(),
            creds.security_token.clone(),
        );
        if !params.callback.is_empty() {
            oss_headers.insert(
                "x-oss-callback".to_owned(),
                STANDARD.encode(params.callback.as_bytes()),
            );
        }
        if !params.callback_var.is_empty() {
            oss_headers.insert(
                "x-oss-callback-var".to_owned(),
                STANDARD.encode(params.callback_var.as_bytes()),
            );
        }

        let canonical_resource = format!("/{}/{}", params.bucket, params.object);
        let auth = sign_oss_v1(
            creds,
            "PUT",
            &md5_b64,
            content_type,
            &date,
            &oss_headers,
            &canonical_resource,
        )?;

        let mut headers = HeaderMap::new();
        headers.insert(DATE, parse_oss_header_value(&date)?);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(
            HeaderName::from_static("content-md5"),
            parse_oss_header_value(&md5_b64)?,
        );
        headers.insert(AUTHORIZATION, parse_oss_header_value(&auth)?);
        headers.insert(USER_AGENT, HeaderValue::from_static(OSS_USER_AGENT));
        for (k, v) in &oss_headers {
            headers.insert(parse_oss_header_name(k)?, parse_oss_header_value(v)?);
        }

        let url = self.object_url(&params.bucket, &params.object);
        let resp = self
            .client
            .put(&url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("OSS PutObject failed: {e}")))?;

        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return validate_oss_callback_response(status, &text);
        }
        Err(HexError::Upstream {
            code: status as i64,
            message: format!("OSS PutObject HTTP {status}: {text}"),
        })
    }

    /// PutObject with automatic HTTP 203 CallbackFailed recovery:
    /// 1) If HTTP 203 callback body already confirms file creation, returns immediately (0 extra calls).
    /// 2) Otherwise polls `verify_dir_fn` with `retry_delays` to confirm the file landed in 115.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_object_with_recovery<F, Fut>(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        body: Vec<u8>,
        expected_sha1: &str,
        expected_name: &str,
        expected_size: i64,
        retry_delays: &[Duration],
        verify_dir_fn: F,
    ) -> Result<OssUploadResult>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Vec<VfsFile>>>,
    {
        let mut res = self.put_object_checked(creds, params, body).await?;
        if res.callback_failed && !res.recovered_from_203 {
            if let Some(verified) = recover_oss_203_upload(
                expected_sha1,
                expected_name,
                expected_size,
                retry_delays,
                verify_dir_fn,
            )
            .await?
            {
                res.file_id = verified.id;
                res.pick_code = verified.pick_code;
                if !verified.sha1.is_empty() {
                    res.sha1 = verified.sha1;
                }
                if !verified.name.is_empty() {
                    res.file_name = verified.name;
                }
                if verified.size > 0 {
                    res.file_size = verified.size;
                }
                res.recovered_from_203 = true;
                return Ok(res);
            }
            return Err(HexError::Upstream {
                code: 203,
                message: format!("OSS CallbackFailed (203): {}", res.raw_body),
            });
        }
        Ok(res)
    }

    /// Initiate a sequential SHA1-enabled multipart upload required by 115.
    pub async fn initiate_multipart(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
    ) -> Result<String> {
        let date = rfc1123_now();
        let mut oss_headers = BTreeMap::new();
        oss_headers.insert(
            OSS_SECURITY_TOKEN_HEADER.to_owned(),
            creds.security_token.clone(),
        );
        oss_headers.insert("x-oss-enable-sha1".to_owned(), "true".to_owned());

        let canonical_resource = format!("/{}/{}?sequential&uploads", params.bucket, params.object);
        let auth = sign_oss_v1(
            creds,
            "POST",
            "",
            "",
            &date,
            &oss_headers,
            &canonical_resource,
        )?;

        let mut headers = HeaderMap::new();
        headers.insert(DATE, parse_oss_header_value(&date)?);
        headers.insert(AUTHORIZATION, parse_oss_header_value(&auth)?);
        headers.insert(USER_AGENT, HeaderValue::from_static(OSS_USER_AGENT));
        for (k, v) in &oss_headers {
            headers.insert(parse_oss_header_name(k)?, parse_oss_header_value(v)?);
        }

        let url = format!(
            "{}?uploads&sequential",
            self.object_url(&params.bucket, &params.object)
        );
        let resp = self
            .client
            .post(&url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("OSS InitiateMultipart failed: {e}")))?;

        let status = resp.status().as_u16();
        let xml = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("OSS InitiateMultipart HTTP {status}: {xml}"),
            });
        }

        extract_xml_tag(&xml, "UploadId").ok_or_else(|| HexError::Upstream {
            code: status as i64,
            message: format!("OSS InitiateMultipart missing UploadId in XML: {xml}"),
        })
    }

    pub async fn upload_part(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        upload_id: &str,
        part_number: usize,
        chunk_data: impl Into<Bytes>,
    ) -> Result<String> {
        let chunk_data: Bytes = chunk_data.into();
        let md5_b64 = STANDARD.encode(Md5::digest(&chunk_data));
        let date = rfc1123_now();

        let mut oss_headers = BTreeMap::new();
        oss_headers.insert(
            OSS_SECURITY_TOKEN_HEADER.to_owned(),
            creds.security_token.clone(),
        );

        let canonical_resource = format!(
            "/{}/{}?partNumber={part_number}&uploadId={upload_id}",
            params.bucket, params.object
        );
        let auth = sign_oss_v1(
            creds,
            "PUT",
            &md5_b64,
            "application/octet-stream",
            &date,
            &oss_headers,
            &canonical_resource,
        )?;

        let mut headers = HeaderMap::new();
        headers.insert(DATE, parse_oss_header_value(&date)?);
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        headers.insert(
            HeaderName::from_static("content-md5"),
            parse_oss_header_value(&md5_b64)?,
        );
        headers.insert(AUTHORIZATION, parse_oss_header_value(&auth)?);
        headers.insert(USER_AGENT, HeaderValue::from_static(OSS_USER_AGENT));
        headers.insert(
            HeaderName::from_static(OSS_SECURITY_TOKEN_HEADER),
            parse_oss_header_value(&creds.security_token)?,
        );

        let url = format!(
            "{}?partNumber={part_number}&uploadId={}",
            self.object_url(&params.bucket, &params.object),
            urlencoding::encode(upload_id)
        );
        let resp = self
            .client
            .put(&url)
            .headers(headers)
            .body(chunk_data)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("OSS UploadPart #{part_number} failed: {e}")))?;

        let status = resp.status().as_u16();
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        if !(200..300).contains(&status) {
            let text = resp.text().await.unwrap_or_default();
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("OSS UploadPart #{part_number} HTTP {status}: {text}"),
            });
        }
        Ok(etag)
    }

    pub async fn complete_multipart(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        upload_id: &str,
        parts: &[(usize, String)],
    ) -> Result<String> {
        let res = self
            .complete_multipart_checked(creds, params, upload_id, parts)
            .await?;
        if res.callback_failed && !res.recovered_from_203 {
            return Err(HexError::Upstream {
                code: 203,
                message: format!("OSS CallbackFailed (203): {}", res.raw_body),
            });
        }
        Ok(res.raw_body)
    }

    /// CompleteMultipartUpload returning structured `OssUploadResult`, preserving HTTP 203
    /// callback payloads for recovery.
    pub async fn complete_multipart_checked(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        upload_id: &str,
        parts: &[(usize, String)],
    ) -> Result<OssUploadResult> {
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (num, etag) in parts {
            let clean_etag = etag.trim_matches('"');
            xml.push_str(&format!(
                "<Part><PartNumber>{num}</PartNumber><ETag>\"{clean_etag}\"</ETag></Part>"
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");

        let date = rfc1123_now();
        let content_type = "application/xml";
        let mut oss_headers = BTreeMap::new();
        oss_headers.insert(
            OSS_SECURITY_TOKEN_HEADER.to_owned(),
            creds.security_token.clone(),
        );
        if !params.callback.is_empty() {
            oss_headers.insert(
                "x-oss-callback".to_owned(),
                STANDARD.encode(params.callback.as_bytes()),
            );
        }
        if !params.callback_var.is_empty() {
            oss_headers.insert(
                "x-oss-callback-var".to_owned(),
                STANDARD.encode(params.callback_var.as_bytes()),
            );
        }

        let canonical_resource =
            format!("/{}/{}?uploadId={upload_id}", params.bucket, params.object);
        let auth = sign_oss_v1(
            creds,
            "POST",
            "",
            content_type,
            &date,
            &oss_headers,
            &canonical_resource,
        )?;

        let mut headers = HeaderMap::new();
        headers.insert(DATE, parse_oss_header_value(&date)?);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(AUTHORIZATION, parse_oss_header_value(&auth)?);
        headers.insert(USER_AGENT, HeaderValue::from_static(OSS_USER_AGENT));
        for (k, v) in &oss_headers {
            headers.insert(parse_oss_header_name(k)?, parse_oss_header_value(v)?);
        }

        let url = format!(
            "{}?uploadId={}",
            self.object_url(&params.bucket, &params.object),
            urlencoding::encode(upload_id)
        );
        let resp = self
            .client
            .post(&url)
            .headers(headers)
            .body(xml)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("OSS CompleteMultipart failed: {e}")))?;

        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return validate_oss_callback_response(status, &text);
        }
        Err(HexError::Upstream {
            code: status as i64,
            message: format!("OSS CompleteMultipart HTTP {status}: {text}"),
        })
    }

    pub async fn abort_multipart(
        &self,
        creds: &OssCredentials,
        params: &OssUploadParams,
        upload_id: &str,
    ) {
        let date = rfc1123_now();
        let mut oss_headers = BTreeMap::new();
        oss_headers.insert(
            OSS_SECURITY_TOKEN_HEADER.to_owned(),
            creds.security_token.clone(),
        );
        let canonical_resource =
            format!("/{}/{}?uploadId={upload_id}", params.bucket, params.object);
        let Ok(auth) = sign_oss_v1(
            creds,
            "DELETE",
            "",
            "",
            &date,
            &oss_headers,
            &canonical_resource,
        ) else {
            return;
        };
        let url = format!(
            "{}?uploadId={}",
            self.object_url(&params.bucket, &params.object),
            urlencoding::encode(upload_id)
        );
        let _ = self
            .client
            .delete(&url)
            .header(DATE, date)
            .header(AUTHORIZATION, auth)
            .header(USER_AGENT, OSS_USER_AGENT)
            .header(OSS_SECURITY_TOKEN_HEADER, &creds.security_token)
            .send()
            .await;
    }

    /// Stream a file from disk into OSS using sequential multipart upload with automatic token refresh.
    pub async fn upload_file_multipart<F, Fut>(
        &self,
        initial_creds: OssCredentials,
        params: &OssUploadParams,
        file: &mut std::fs::File,
        file_size: u64,
        refresh_creds: F,
    ) -> Result<String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<OssCredentials>>,
    {
        let res = self
            .upload_file_multipart_checked(initial_creds, params, file, file_size, refresh_creds)
            .await?;
        if res.callback_failed && !res.recovered_from_203 {
            return Err(HexError::Upstream {
                code: 203,
                message: format!("OSS CallbackFailed (203): {}", res.raw_body),
            });
        }
        Ok(res.raw_body)
    }

    /// Pipelined multipart upload returning structured `OssUploadResult` (including HTTP 203 metadata).
    /// Uploads up to 3 parts concurrently via `buffer_unordered(3)` with zero-copy `Bytes` retries
    /// and shared STS credential refresh.
    pub async fn upload_file_multipart_checked<F, Fut>(
        &self,
        initial_creds: OssCredentials,
        params: &OssUploadParams,
        file: &mut std::fs::File,
        file_size: u64,
        refresh_creds: F,
    ) -> Result<OssUploadResult>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<OssCredentials>>,
    {
        let chunks = plan_multipart_chunks(file_size, OSS_DEFAULT_PART_SIZE)?;
        let upload_id = self.initiate_multipart(&initial_creds, params).await?;
        let creds_state = Arc::new(tokio::sync::RwLock::new((initial_creds, Instant::now())));
        let refresh_lock = tokio::sync::Mutex::new(refresh_creds);

        #[cfg(unix)]
        let file_shared = Arc::new(file.try_clone()?);
        #[cfg(not(unix))]
        let file_shared = Arc::new(parking_lot::Mutex::new(file.try_clone()?));

        let maybe_refresh = |seen_token_at: Instant, force: bool| {
            let creds_state = Arc::clone(&creds_state);
            let refresh_lock = &refresh_lock;
            async move {
                let mut refresh_guard = refresh_lock.lock().await;
                {
                    let current = creds_state.read().await;
                    if current.1 > seen_token_at
                        || (!force && current.1.elapsed() < Duration::from_secs(45 * 60))
                    {
                        return Ok(current.0.clone());
                    }
                }
                let next = (*refresh_guard)().await?;
                let mut write_guard = creds_state.write().await;
                *write_guard = (next.clone(), Instant::now());
                Ok(next)
            }
        };

        let mut completed: Vec<(usize, String)> = Vec::with_capacity(chunks.len());
        let upload_id_ref = upload_id.as_str();
        let mut part_stream = stream::iter(chunks)
            .map(|chunk| {
                let creds_state = Arc::clone(&creds_state);
                let file_shared = Arc::clone(&file_shared);
                async move {
                    let (mut creds, mut token_at) = {
                        let guard = creds_state.read().await;
                        (guard.0.clone(), guard.1)
                    };
                    if token_at.elapsed() >= Duration::from_secs(45 * 60) {
                        creds = maybe_refresh(token_at, false).await?;
                        token_at = creds_state.read().await.1;
                    }

                    let offset = chunk.offset;
                    let size = chunk.size as usize;
                    let raw = tokio::task::spawn_blocking(move || {
                        read_file_chunk_at(&file_shared, offset, size)
                    })
                    .await
                    .map_err(|e| HexError::Other(format!("multipart read join error: {e}")))??;
                    let buf = Bytes::from(raw);

                    // Retry transient per-part failures up to 3 attempts with O(1) Bytes::clone().
                    let mut last_err = None;
                    for attempt in 0..3u32 {
                        match self
                            .upload_part(
                                &creds,
                                params,
                                upload_id_ref,
                                chunk.part_number,
                                buf.clone(),
                            )
                            .await
                        {
                            Ok(etag) => return Ok((chunk.part_number, etag)),
                            Err(e) => {
                                let should_refresh = is_oss_auth_expired_error(&e)
                                    || token_at.elapsed() >= Duration::from_secs(45 * 60);
                                last_err = Some(e);
                                if attempt < 2 {
                                    if should_refresh
                                        && let Ok(next) = maybe_refresh(token_at, true).await
                                    {
                                        creds = next;
                                        token_at = creds_state.read().await.1;
                                    }
                                    let backoff_ms = 500u64 * (1u64 << attempt);
                                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                                }
                            }
                        }
                    }

                    Err(last_err.unwrap_or_else(|| {
                        HexError::Other(format!("multipart part {} failed", chunk.part_number))
                    }))
                }
            })
            .buffer_unordered(OSS_MULTIPART_CONCURRENCY);

        let mut part_err: Option<HexError> = None;
        while let Some(res) = part_stream.next().await {
            match res {
                Ok(pair) => completed.push(pair),
                Err(e) => {
                    part_err = Some(e);
                    break;
                }
            }
        }
        drop(part_stream);

        if let Some(err) = part_err {
            let creds = creds_state.read().await.0.clone();
            self.abort_multipart(&creds, params, &upload_id).await;
            return Err(err);
        }

        // OSS CompleteMultipartUpload requires parts ordered by PartNumber ascending.
        completed.sort_by_key(|(part_num, _)| *part_num);

        let (mut creds, token_at) = {
            let guard = creds_state.read().await;
            (guard.0.clone(), guard.1)
        };
        if token_at.elapsed() >= Duration::from_secs(45 * 60) {
            match maybe_refresh(token_at, false).await {
                Ok(next) => {
                    creds = next;
                }
                Err(e) => {
                    self.abort_multipart(&creds, params, &upload_id).await;
                    return Err(e);
                }
            }
        }

        match self
            .complete_multipart_checked(&creds, params, &upload_id, &completed)
            .await
        {
            Ok(res) => Ok(res),
            Err(e) if is_oss_auth_expired_error(&e) => {
                let seen_at = creds_state.read().await.1;
                match maybe_refresh(seen_at, true).await {
                    Ok(next) => {
                        creds = next;
                        match self
                            .complete_multipart_checked(&creds, params, &upload_id, &completed)
                            .await
                        {
                            Ok(res) => Ok(res),
                            Err(err2) => {
                                self.abort_multipart(&creds, params, &upload_id).await;
                                Err(err2)
                            }
                        }
                    }
                    Err(refresh_err) => {
                        self.abort_multipart(&creds, params, &upload_id).await;
                        Err(refresh_err)
                    }
                }
            }
            Err(e) => {
                self.abort_multipart(&creds, params, &upload_id).await;
                Err(e)
            }
        }
    }

    /// Sequential multipart upload with automatic HTTP 203 CallbackFailed recovery.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_file_multipart_with_recovery<F, Fut, V, VFut>(
        &self,
        initial_creds: OssCredentials,
        params: &OssUploadParams,
        file: &mut std::fs::File,
        file_size: u64,
        expected_sha1: &str,
        expected_name: &str,
        retry_delays: &[Duration],
        refresh_creds: F,
        verify_dir_fn: V,
    ) -> Result<OssUploadResult>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<OssCredentials>>,
        V: FnMut() -> VFut,
        VFut: Future<Output = Result<Vec<VfsFile>>>,
    {
        let mut res = self
            .upload_file_multipart_checked(initial_creds, params, file, file_size, refresh_creds)
            .await?;
        if res.callback_failed && !res.recovered_from_203 {
            if let Some(verified) = recover_oss_203_upload(
                expected_sha1,
                expected_name,
                file_size as i64,
                retry_delays,
                verify_dir_fn,
            )
            .await?
            {
                res.file_id = verified.id;
                res.pick_code = verified.pick_code;
                if !verified.sha1.is_empty() {
                    res.sha1 = verified.sha1;
                }
                if !verified.name.is_empty() {
                    res.file_name = verified.name;
                }
                if verified.size > 0 {
                    res.file_size = verified.size;
                }
                res.recovered_from_203 = true;
                return Ok(res);
            }
            return Err(HexError::Upstream {
                code: 203,
                message: format!("OSS CallbackFailed (203): {}", res.raw_body),
            });
        }
        Ok(res)
    }
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(xml[start..start + end].trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::{post, put};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn plans_multipart_chunks_respecting_limit() {
        let chunks = plan_multipart_chunks(50 * 1024 * 1024, OSS_DEFAULT_PART_SIZE).unwrap();
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0].offset, 0);
        assert_eq!(chunks[3].size, 2 * 1024 * 1024);
    }

    #[test]
    fn signs_oss_v1_deterministically() {
        let creds = OssCredentials {
            access_key_id: "STS.demo".into(),
            access_key_secret: "secret123".into(),
            security_token: "tok".into(),
        };
        let mut h = BTreeMap::new();
        h.insert("x-oss-security-token".into(), "tok".into());
        let auth = sign_oss_v1(
            &creds,
            "PUT",
            "abc",
            "application/octet-stream",
            "Fri, 25 Dec 2026 00:00:00 GMT",
            &h,
            "/bucket/obj",
        )
        .unwrap();
        assert!(auth.starts_with("OSS STS.demo:"));
    }

    #[test]
    fn parses_and_normalizes_dynamic_upload_endpoints_for_public_and_internal() {
        let json = serde_json::json!({
            "endpoint": "https://oss-cn-guangzhou.aliyuncs.com/",
            "gettokenurl": "https://uplb.115.com/3.0/gettoken.php"
        });
        let pub_ep = parse_upload_endpoint_json(&json, false).unwrap();
        assert_eq!(pub_ep.endpoint, "oss-cn-guangzhou.aliyuncs.com");
        assert_eq!(
            pub_ep.get_token_url.as_deref(),
            Some("https://uplb.115.com/3.0/gettoken.php")
        );
        assert!(pub_ep.dynamic);

        let int_ep = parse_upload_endpoint_json(&json, true).unwrap();
        assert_eq!(int_ep.endpoint, "oss-cn-guangzhou-internal.aliyuncs.com");

        // Nested under data object
        let nested = serde_json::json!({
            "state": true,
            "data": { "endpoint": "http://oss-cn-beijing.aliyuncs.com" }
        });
        let ep2 = parse_upload_endpoint_json(&nested, false).unwrap();
        assert_eq!(ep2.endpoint, "oss-cn-beijing.aliyuncs.com");
    }

    #[test]
    fn parses_oss_203_inline_callback_json_and_matches_cloud_files_strictly() {
        let body_203 = r#"{"state":true,"data":{"file_id":"9988","pick_code":"pc203inline","sha1":"AABB","file_name":"demo.mkv","file_size":4096}}"#;
        let parsed = parse_oss_callback_body(203, body_203);
        assert!(parsed.callback_failed);
        assert!(parsed.recovered_from_203);
        assert_eq!(parsed.pick_code, "pc203inline");
        assert_eq!(parsed.file_id, "9988");

        // Conflicting SHA1 for same filename must NOT match
        let cloud_files = vec![VfsFile {
            id: "old1".into(),
            name: "demo.mkv".into(),
            size: 4096,
            sha1: "0000000000000000000000000000000000000000".into(),
            pick_code: "pc_old".into(),
            ..Default::default()
        }];
        assert!(
            match_uploaded_cloud_file(
                &cloud_files,
                "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
                "demo.mkv",
                4096
            )
            .is_none()
        );

        // Matching SHA1 (case-insensitive) recovers cleanly
        let cloud_ok = vec![VfsFile {
            id: "new1".into(),
            name: "demo.mkv".into(),
            size: 4096,
            sha1: "abcdef0123456789abcdef0123456789abcdef01".into(),
            pick_code: "pc_new".into(),
            ..Default::default()
        }];
        let matched = match_uploaded_cloud_file(
            &cloud_ok,
            "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
            "demo.mkv",
            4096,
        )
        .unwrap();
        assert_eq!(matched.pick_code, "pc_new");
    }

    #[tokio::test]
    async fn put_object_and_complete_multipart_recover_from_http_203() {
        let app = Router::new()
            .route(
                "/test-bucket/put-203-verify.mkv",
                put(|| async {
                    (
                        StatusCode::NON_AUTHORITATIVE_INFORMATION,
                        "<Error><Code>CallbackFailed</Code><Message>timeout</Message></Error>",
                    )
                }),
            )
            .route(
                "/test-bucket/put-203-inline.mkv",
                put(|| async {
                    (
                        StatusCode::NON_AUTHORITATIVE_INFORMATION,
                        r#"{"state":true,"data":{"file_id":"f203","pick_code":"pc_inline_203","sha1":"AAA111","file_name":"put-203-inline.mkv","file_size":5}}"#,
                    )
                }),
            )
            .route(
                "/test-bucket/mp-203.mkv",
                post(|| async {
                    (
                        StatusCode::NON_AUTHORITATIVE_INFORMATION,
                        "<Error><Code>CallbackFailed</Code><Message>502 from callback</Message></Error>",
                    )
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let uploader =
            OssUploader::new_with_base_url(reqwest::Client::new(), format!("http://{addr}"));
        let creds = OssCredentials {
            access_key_id: "STS.test".into(),
            access_key_secret: "secret".into(),
            security_token: "token".into(),
        };

        // 1. Inline 203 recovery: 0 directory list calls needed!
        let verify_calls = Arc::new(AtomicUsize::new(0));
        let vc = verify_calls.clone();
        let inline_res = uploader
            .put_object_with_recovery(
                &creds,
                &OssUploadParams {
                    bucket: "test-bucket".into(),
                    object: "put-203-inline.mkv".into(),
                    callback: "{}".into(),
                    callback_var: "{}".into(),
                },
                b"hello".to_vec(),
                "AAA111",
                "put-203-inline.mkv",
                5,
                &[Duration::ZERO],
                move || {
                    let vc = vc.clone();
                    async move {
                        vc.fetch_add(1, Ordering::SeqCst);
                        Ok(Vec::new())
                    }
                },
            )
            .await
            .unwrap();
        assert!(inline_res.recovered_from_203);
        assert_eq!(inline_res.pick_code, "pc_inline_203");
        assert_eq!(verify_calls.load(Ordering::SeqCst), 0);

        // 2. XML 203 CallbackFailed: recovers on 2nd directory verification attempt.
        let attempts = Arc::new(AtomicUsize::new(0));
        let att = attempts.clone();
        let verified_res = uploader
            .put_object_with_recovery(
                &creds,
                &OssUploadParams {
                    bucket: "test-bucket".into(),
                    object: "put-203-verify.mkv".into(),
                    callback: "{}".into(),
                    callback_var: "{}".into(),
                },
                b"hello".to_vec(),
                "BBB222",
                "put-203-verify.mkv",
                5,
                &[Duration::ZERO, Duration::ZERO],
                move || {
                    let att = att.clone();
                    async move {
                        let n = att.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            return Ok(Vec::new());
                        }
                        Ok(vec![VfsFile {
                            id: "f_ok".into(),
                            name: "put-203-verify.mkv".into(),
                            size: 5,
                            sha1: "bbb222".into(),
                            pick_code: "pc_verified_203".into(),
                            ..Default::default()
                        }])
                    }
                },
            )
            .await
            .unwrap();
        assert!(verified_res.recovered_from_203);
        assert_eq!(verified_res.pick_code, "pc_verified_203");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // 3. CompleteMultipartUpload returning HTTP 203 preserves callback_failed=true.
        let mp_res = uploader
            .complete_multipart_checked(
                &creds,
                &OssUploadParams {
                    bucket: "test-bucket".into(),
                    object: "mp-203.mkv".into(),
                    callback: "{}".into(),
                    callback_var: "{}".into(),
                },
                "uid-1",
                &[(1, "\"etag1\"".into())],
            )
            .await
            .unwrap();
        assert_eq!(mp_res.status, 203);
        assert!(mp_res.callback_failed);
    }

    #[tokio::test]
    async fn m24_invalid_upstream_oss_headers_return_error_instead_of_panicking() {
        let uploader = OssUploader::new_with_base_url(reqwest::Client::new(), "http://127.0.0.1:1");
        let bad_creds = OssCredentials {
            access_key_id: "ak\r\nbad".into(),
            access_key_secret: "sk".into(),
            security_token: "tok\r\ninjected".into(),
        };
        let params = OssUploadParams {
            bucket: "b".into(),
            object: "o".into(),
            callback: String::new(),
            callback_var: String::new(),
        };

        let err1 = uploader
            .put_object_checked(&bad_creds, &params, b"hi".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(err1, HexError::Upstream { .. }), "got: {err1:?}");

        let err2 = uploader
            .initiate_multipart(&bad_creds, &params)
            .await
            .unwrap_err();
        assert!(matches!(err2, HexError::Upstream { .. }), "got: {err2:?}");

        let err3 = uploader
            .upload_part(&bad_creds, &params, "u1", 1, b"chunk".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(err3, HexError::Upstream { .. }), "got: {err3:?}");

        let err4 = uploader
            .complete_multipart_checked(&bad_creds, &params, "u1", &[(1, "\"e1\"".into())])
            .await
            .unwrap_err();
        assert!(matches!(err4, HexError::Upstream { .. }), "got: {err4:?}");
    }
}
