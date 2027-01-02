use super::*;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD as BASE64_URL_SAFE},
};

const EMBY_REMOTE_SUBTITLE_MAX_PLUGINS: usize = 8;

/// Static ISO-639 culture metadata for `GET /Localization/Cultures`.
const EMBY_LOCALIZATION_CULTURES: &[(&str, &str, &str, &[&str])] = &[
    ("Chinese", "zh", "zho", &["zho", "chi"]),
    ("Cantonese", "yue", "yue", &["yue"]),
    ("English", "en", "eng", &["eng"]),
    ("Japanese", "ja", "jpn", &["jpn"]),
    ("Korean", "ko", "kor", &["kor"]),
    ("French", "fr", "fra", &["fra", "fre"]),
    ("German", "de", "deu", &["deu", "ger"]),
    ("Spanish", "es", "spa", &["spa"]),
    ("Italian", "it", "ita", &["ita"]),
    ("Portuguese", "pt", "por", &["por"]),
    ("Russian", "ru", "rus", &["rus"]),
    ("Arabic", "ar", "ara", &["ara"]),
    ("Hindi", "hi", "hin", &["hin"]),
    ("Thai", "th", "tha", &["tha"]),
    ("Vietnamese", "vi", "vie", &["vie"]),
    ("Indonesian", "id", "ind", &["ind"]),
    ("Malay", "ms", "msa", &["msa", "may"]),
    ("Dutch", "nl", "nld", &["nld", "dut"]),
    ("Polish", "pl", "pol", &["pol"]),
    ("Swedish", "sv", "swe", &["swe"]),
    ("Turkish", "tr", "tur", &["tur"]),
    ("Ukrainian", "uk", "ukr", &["ukr"]),
    ("Czech", "cs", "ces", &["ces", "cze"]),
];

/// Static ISO-3166 country metadata for `GET /Localization/Countries`.
const EMBY_LOCALIZATION_COUNTRIES: &[(&str, &str, &str)] = &[
    ("China", "CN", "CHN"),
    ("Hong Kong", "HK", "HKG"),
    ("Taiwan", "TW", "TWN"),
    ("Singapore", "SG", "SGP"),
    ("United States", "US", "USA"),
    ("United Kingdom", "GB", "GBR"),
    ("Japan", "JP", "JPN"),
    ("South Korea", "KR", "KOR"),
    ("France", "FR", "FRA"),
    ("Germany", "DE", "DEU"),
    ("Spain", "ES", "ESP"),
    ("Italy", "IT", "ITA"),
    ("Canada", "CA", "CAN"),
    ("Australia", "AU", "AUS"),
    ("Russia", "RU", "RUS"),
    ("India", "IN", "IND"),
    ("Brazil", "BR", "BRA"),
    ("Mexico", "MX", "MEX"),
    ("Netherlands", "NL", "NLD"),
    ("Sweden", "SE", "SWE"),
    ("Thailand", "TH", "THA"),
    ("Vietnam", "VN", "VNM"),
    ("Indonesia", "ID", "IDN"),
    ("Malaysia", "MY", "MYS"),
];

/// Static parental rating scale for `GET /Localization/ParentalRatings`.
const EMBY_LOCALIZATION_PARENTAL_RATINGS: &[(&str, i64)] = &[
    ("G", 1),
    ("TV-Y", 1),
    ("TV-G", 1),
    ("TV-Y7", 4),
    ("PG", 5),
    ("TV-PG", 5),
    ("PG-13", 7),
    ("TV-14", 7),
    ("R", 8),
    ("TV-MA", 9),
    ("NC-17", 10),
    ("NR", 1000),
];

/// Static UI language options for `GET /Localization/Options`.
const EMBY_LOCALIZATION_OPTIONS: &[(&str, &str)] = &[
    ("中文 (简体)", "zh-CN"),
    ("中文 (繁體)", "zh-TW"),
    ("English (United States)", "en-US"),
    ("日本語", "ja"),
    ("한국어", "ko"),
];

/// `GET /Localization/Cultures`
pub(super) async fn emby_localization_cultures(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let items: Vec<Value> = EMBY_LOCALIZATION_CULTURES
        .iter()
        .map(|(name, two, three, threes)| {
            json!({
                "Name": name,
                "DisplayName": name,
                "TwoLetterISOLanguageName": two,
                "ThreeLetterISOLanguageName": three,
                "ThreeLetterISOLanguageNames": threes,
            })
        })
        .collect();
    Json(items).into_response()
}

/// `GET /Localization/Countries`
pub(super) async fn emby_localization_countries(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let items: Vec<Value> = EMBY_LOCALIZATION_COUNTRIES
        .iter()
        .map(|(name, two, three)| {
            json!({
                "Name": name,
                "DisplayName": name,
                "EnglishName": name,
                "TwoLetterISORegionName": two,
                "ThreeLetterISORegionName": three,
            })
        })
        .collect();
    Json(items).into_response()
}

/// `GET /Localization/ParentalRatings`
pub(super) async fn emby_localization_parental_ratings(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let items: Vec<Value> = EMBY_LOCALIZATION_PARENTAL_RATINGS
        .iter()
        .map(|(name, value)| {
            json!({
                "Name": name,
                "Value": value,
            })
        })
        .collect();
    Json(items).into_response()
}

/// `GET /Localization/Options`
pub(super) async fn emby_localization_options(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let items: Vec<Value> = EMBY_LOCALIZATION_OPTIONS
        .iter()
        .map(|(name, value)| {
            json!({
                "Name": name,
                "Value": value,
            })
        })
        .collect();
    Json(items).into_response()
}

/// `GET /FallbackFont/Fonts`: returns an empty list (Lux does not host custom fallback font packs).
pub(super) async fn emby_fallback_fonts(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    Json(json!([])).into_response()
}

/// `GET /FallbackFont/Fonts/{name}`: no server-hosted fallback fonts exist, returns 404.
pub(super) async fn emby_fallback_font_file(
    headers: HeaderMap,
    Path(_name): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

#[derive(Deserialize, Serialize)]
struct EmbyRemoteSubtitleToken {
    p: String,
    c: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    f: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
    #[serde(default)]
    x: bool,
}

fn encode_remote_subtitle_id(token: &EmbyRemoteSubtitleToken) -> Option<String> {
    serde_json::to_vec(token)
        .ok()
        .map(|bytes| BASE64_URL_SAFE.encode(bytes))
}

fn decode_remote_subtitle_id(raw: &str) -> Option<EmbyRemoteSubtitleToken> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2_048 {
        return None;
    }
    let decoded = BASE64_URL_SAFE.decode(trimmed).ok()?;
    let token: EmbyRemoteSubtitleToken = serde_json::from_slice(&decoded).ok()?;
    if token.p.trim().is_empty() || token.c.trim().is_empty() {
        return None;
    }
    Some(token)
}

fn parse_host_provider_ids(raw: Option<&str>) -> BTreeMap<String, String> {
    raw.and_then(|json_str| serde_json::from_str::<BTreeMap<String, String>>(json_str).ok())
        .unwrap_or_default()
}

fn map_subtitle_sidecar_write_error(
    error: crate::application::plugins::host_api::SubtitleSidecarWriteError,
) -> StatusCode {
    use crate::application::plugins::host_api::SubtitleSidecarWriteError;
    match error {
        SubtitleSidecarWriteError::InvalidParams(_) => StatusCode::BAD_REQUEST,
        SubtitleSidecarWriteError::NotFound(_) => StatusCode::NOT_FOUND,
        SubtitleSidecarWriteError::Conflict(_) => StatusCode::CONFLICT,
        SubtitleSidecarWriteError::UnsafePath(_) => StatusCode::FORBIDDEN,
        SubtitleSidecarWriteError::Io(_) | SubtitleSidecarWriteError::Storage(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

fn map_subtitle_plugin_error(error: PluginServiceError) -> StatusCode {
    match error {
        PluginServiceError::InvalidRequest(_) | PluginServiceError::InvalidConfig => {
            StatusCode::BAD_REQUEST
        }
        PluginServiceError::UnknownPlugin(_) => StatusCode::NOT_FOUND,
        PluginServiceError::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
        PluginServiceError::PermissionApprovalRequired(_)
        | PluginServiceError::BuiltinPluginCannotBeUninstalled(_)
        | PluginServiceError::IncompatibleEdition { .. } => StatusCode::CONFLICT,
        PluginServiceError::Unavailable(_)
        | PluginServiceError::Runtime(_)
        | PluginServiceError::Storage(_)
        | PluginServiceError::Store(_)
        | PluginServiceError::ConfigIo(_)
        | PluginServiceError::InvalidResponse
        | PluginServiceError::NoUpdate
        | PluginServiceError::ImageAsset(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// `GET /Items/{item_id}/RemoteSearch/Subtitles/{language}`:
/// Admin-only remote subtitle search delegated exclusively to enabled Plugin Platform v2 subtitle
/// plugins (never direct HTTP from core).
pub(super) async fn emby_remote_search_subtitles(
    headers: HeaderMap,
    Path((item_id, language)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let principal = match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let language = language.trim();
    if language.is_empty() || language.chars().count() > 32 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let item_id = emby_internal_id(&item_id);
    let item = match state.plugins().get_plugin_host_item(&item_id).await {
        Ok(Some(item)) => item,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let plugins = match state.plugins().list_subtitle_plugins().await {
        Ok(plugins) => plugins,
        Err(error) => return map_subtitle_plugin_error(error).into_response(),
    };
    if plugins.is_empty() {
        return Json(json!([])).into_response();
    }

    let provider_ids = parse_host_provider_ids(item.provider_ids_json.as_deref());
    let duration_seconds = item
        .runtime_ticks
        .filter(|&ticks| ticks > 0)
        .map(|ticks| ticks / 10_000_000);
    let mut results = Vec::new();
    for plugin in plugins.into_iter().take(EMBY_REMOTE_SUBTITLE_MAX_PLUGINS) {
        let rpc_request = crate::application::plugin_protocol::SubtitleSearchRpcRequest {
            item_id: item.id.clone(),
            item_type: item.item_type.clone(),
            title: item.title.clone(),
            original_title: item.original_title.clone(),
            year: item.production_year,
            season_number: item.season_number,
            episode_number: item.episode_number,
            languages: vec![language.to_owned()],
            provider_ids: provider_ids.clone(),
            duration_seconds,
        };
        let search_result = match state
            .plugins()
            .search_subtitles(&plugin.id, rpc_request)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    plugin_id = %plugin.id,
                    error = %error,
                    "emby remote subtitle search skipped failing plugin"
                );
                continue;
            }
        };
        for candidate in search_result.candidates {
            let token = EmbyRemoteSubtitleToken {
                p: plugin.id.clone(),
                c: candidate.id.clone(),
                l: (!candidate.language.trim().is_empty()).then(|| candidate.language.clone()),
                f: (!candidate.format.trim().is_empty()).then(|| candidate.format.clone()),
                t: (!candidate.title.trim().is_empty()).then(|| candidate.title.clone()),
                x: candidate.forced,
            };
            let Some(encoded_id) = encode_remote_subtitle_id(&token) else {
                continue;
            };
            let provider_name = candidate
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(plugin.name.as_str());
            let mut entry = serde_json::Map::from_iter([
                ("Id".to_owned(), json!(encoded_id)),
                ("Name".to_owned(), json!(candidate.title)),
                ("ProviderName".to_owned(), json!(provider_name)),
                (
                    "ThreeLetterISOLanguageName".to_owned(),
                    json!(candidate.language),
                ),
                ("Format".to_owned(), json!(candidate.format)),
                ("IsForced".to_owned(), json!(candidate.forced)),
                (
                    "IsHearingImpaired".to_owned(),
                    json!(candidate.hearing_impaired),
                ),
                ("IsHashMatch".to_owned(), json!(false)),
            ]);
            if let Some(downloads) = candidate.downloads {
                entry.insert("DownloadCount".to_owned(), json!(downloads));
            }
            if let Some(score) = candidate.score {
                entry.insert("CommunityRating".to_owned(), json!(score));
            }
            results.push(Value::Object(entry));
        }
    }
    Json(results).into_response()
}

/// `POST /Items/{item_id}/RemoteSearch/Subtitles/{subtitle_id}`:
/// Downloads a previously searched candidate through Plugin Platform v2 and writes the sidecar
/// subtitle inside the verified library root.
pub(super) async fn emby_download_remote_subtitle(
    headers: HeaderMap,
    Path((item_id, subtitle_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let principal = match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(token) = decode_remote_subtitle_id(&subtitle_id) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_id = emby_internal_id(&item_id);
    match state.plugins().get_plugin_host_item(&item_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let plugin_id = match state
        .plugins()
        .resolve_subtitle_plugin_id(Some(token.p.as_str()))
        .await
    {
        Ok(plugin_id) => plugin_id,
        Err(error) => return map_subtitle_plugin_error(error).into_response(),
    };
    let downloaded = match state
        .plugins()
        .download_subtitle(
            &plugin_id,
            crate::application::plugin_protocol::SubtitleDownloadRpcRequest {
                candidate_id: token.c,
                language: token.l,
                format: token.f,
            },
        )
        .await
    {
        Ok(downloaded) => downloaded,
        Err(error) => return map_subtitle_plugin_error(error).into_response(),
    };
    let title = downloaded
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            token
                .t
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
    let is_forced = downloaded.forced || token.x;
    match state
        .plugins()
        .write_item_subtitle_sidecar(
            crate::application::plugins::host_api::SubtitleSidecarWriteInput {
                item_id: &item_id,
                media_source_id: None,
                language: &downloaded.language,
                format: &downloaded.format,
                content: &downloaded.content,
                title,
                is_default: false,
                is_forced,
                overwrite: true,
            },
        )
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => map_subtitle_sidecar_write_error(error).into_response(),
    }
}

#[derive(Deserialize)]
struct EmbyUploadSubtitleRequest {
    #[serde(rename = "Language", alias = "language")]
    language: String,
    #[serde(rename = "Format", alias = "format")]
    format: String,
    #[serde(rename = "IsForced", alias = "isForced", default)]
    is_forced: bool,
    #[serde(rename = "IsDefault", alias = "isDefault", default)]
    is_default: bool,
    #[serde(rename = "Data", alias = "data")]
    data: String,
    #[serde(rename = "Title", alias = "title", default)]
    title: Option<String>,
}

/// `POST /Videos/{item_id}/Subtitles`:
/// Admin-only Base64 subtitle upload, persisted as a sidecar subtitle through
/// `PluginService::write_item_subtitle_sidecar` (enforcing format allowlist, size cap, UTF-8
/// validation, and canonicalized library-root boundaries).
pub(super) async fn emby_upload_video_subtitle(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let principal = match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let request: EmbyUploadSubtitleRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let cleaned_base64: String = request
        .data
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    if cleaned_base64.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let decoded_bytes = match BASE64_STANDARD.decode(&cleaned_base64) {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if decoded_bytes.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if decoded_bytes.len() > lux_plugin_protocol::MAX_SUBTITLE_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let decoded_text = match String::from_utf8(decoded_bytes) {
        Ok(text) => text,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let content = decoded_text
        .strip_prefix('\u{feff}')
        .unwrap_or(&decoded_text);
    let item_id = emby_internal_id(&item_id);
    match state.plugins().get_plugin_host_item(&item_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let title = request
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match state
        .plugins()
        .write_item_subtitle_sidecar(
            crate::application::plugins::host_api::SubtitleSidecarWriteInput {
                item_id: &item_id,
                media_source_id: None,
                language: &request.language,
                format: &request.format,
                content,
                title,
                is_default: request.is_default,
                is_forced: request.is_forced,
                overwrite: true,
            },
        )
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => map_subtitle_sidecar_write_error(error).into_response(),
    }
}
