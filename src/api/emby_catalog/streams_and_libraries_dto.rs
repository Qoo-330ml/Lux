use super::*;

pub(in super::super) fn emby_media_stream_json(
    stream: &crate::application::catalog::CatalogStream,
) -> Value {
    let language = emby_language_code(stream.language.as_deref());
    let stream_type = emby_stream_type(&stream.stream_type);
    let base_title = emby_media_stream_base_title(stream);
    let display_title = base_title.clone().unwrap_or_else(|| stream_type.to_owned());
    let mut value = json!({
        "Index": stream.index,
        "Type": stream_type,
        "Codec": stream.codec,
        "Language": language,
        "DisplayTitle": display_title,
        "AttachmentSize": 0,
        "IsAnamorphic": false,
        "Protocol": if stream.is_external { "Http" } else { "File" },
        "SupportsExternalStream": stream.is_external,
        "IsExternal": stream.is_external,
        "IsDefault": stream.is_default,
        "IsForced": stream.is_forced,
    });
    if let Some(display_language) = emby_stream_display_language(stream) {
        value["DisplayLanguage"] = Value::String(display_language);
    }
    if let Some(title) = emby_media_stream_title(stream, base_title.as_deref()) {
        value["Title"] = Value::String(title);
    }
    if let Value::Object(object) = &mut value {
        for (key, detail) in &stream.details {
            let Some(detail) = normalize_emby_media_stream_detail(key, detail) else {
                continue;
            };
            object.entry(key.clone()).or_insert(detail);
        }
    }
    value
}

/// Subtitle file extension for the `Stream.<ext>` delivery route. Unknown codecs get no extension
/// so the URL keeps pointing at the extensionless route instead of promising a format.
fn emby_subtitle_delivery_extension(codec: Option<&str>) -> Option<&'static str> {
    match codec?.trim().to_ascii_lowercase().as_str() {
        "srt" | "subrip" => Some("srt"),
        "ass" | "ssa" => Some("ass"),
        "vtt" | "webvtt" => Some("vtt"),
        _ => None,
    }
}

/// Emby delivery metadata for subtitle tracks. External files are fetched through the subtitle
/// route (a relative URL without credentials; clients append their own token); embedded tracks
/// stay inside the container.
fn emby_insert_subtitle_delivery(
    value: &mut Value,
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    stream: &crate::application::catalog::CatalogStream,
) {
    value["IsExternalUrl"] = Value::Bool(false);
    if !stream.is_external {
        value["DeliveryMethod"] = Value::String("Embed".to_owned());
        value["SubtitleLocationType"] = Value::String("InternalStream".to_owned());
        return;
    }
    value["DeliveryMethod"] = Value::String("External".to_owned());
    value["SubtitleLocationType"] = Value::String("ExternalFile".to_owned());
    let suffix = emby_subtitle_delivery_extension(stream.codec.as_deref())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    value["DeliveryUrl"] = Value::String(format!(
        "/Videos/{}/{}/Subtitles/{}/Stream{suffix}",
        percent_encode_filename(&emby_public_id(item_id)),
        percent_encode_filename(&emby_public_source_id(&source.id, &source.source_kind)),
        stream.index,
    ));
}

pub(super) fn emby_media_source_stream_json(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    stream: &crate::application::catalog::CatalogStream,
) -> Value {
    let stream_type = emby_stream_type(&stream.stream_type);
    let mut value = emby_media_stream_json(stream);
    if stream_type == "Subtitle" {
        emby_insert_subtitle_delivery(&mut value, item_id, source, stream);
    }
    if stream_type != "Video" {
        return value;
    }
    let Some(quality_label) = source
        .quality_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return value;
    };

    let current_title = value
        .get("DisplayTitle")
        .and_then(Value::as_str)
        .unwrap_or("Video");
    if current_title.eq_ignore_ascii_case("Video") {
        value["DisplayTitle"] = Value::String(quality_label.to_owned());
    } else if emby_title_has_resolution(current_title) {
        // The probed frame size already produced a resolution; the filename label can disagree
        // with the real file, so do not stack a second one.
    } else if !contains_ascii_case_insensitive(current_title, quality_label) {
        value["DisplayTitle"] = Value::String(format!("{quality_label} {current_title}"));
    }
    value
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .any(|window| window.eq_ignore_ascii_case(needle_bytes))
}

/// True when a display title already starts with a resolution token such as `1080p`.
fn emby_title_has_resolution(title: &str) -> bool {
    title
        .split_whitespace()
        .next()
        .and_then(|word| word.strip_suffix('p'))
        .is_some_and(|digits| digits.len() >= 3 && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Human readable track descriptor without the source level quality label.
///
/// Emby clients render the stream `DisplayTitle` as-is (Hills: `DisplayTitle -> Title ->
/// DisplayLanguage -> Language -> "und"`), so the descriptor has to carry the codec, the dynamic
/// range and the bit depth instead of a bare stream type. `None` means the stored row has no
/// inspectable detail at all and the caller falls back to the stream type.
fn emby_media_stream_base_title(
    stream: &crate::application::catalog::CatalogStream,
) -> Option<String> {
    match emby_stream_type(&stream.stream_type) {
        "Video" => emby_video_stream_title(stream),
        "Audio" => emby_audio_stream_title(stream),
        "Subtitle" => emby_subtitle_stream_title(stream),
        _ => emby_stored_stream_title(stream, ""),
    }
}

/// `Title` is the human readable track name. Probe metadata already stores the plugin's `Title`
/// for new rows; older rows only have the legacy probe `DisplayTitle`, which is exactly the base
/// descriptor and therefore still worth exposing.
fn emby_media_stream_title(
    stream: &crate::application::catalog::CatalogStream,
    base_title: Option<&str>,
) -> Option<String> {
    let probed = stream
        .details
        .get("Title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    probed
        .map(str::to_owned)
        .or_else(|| base_title.map(str::to_owned))
}

/// Legacy probe rows stored the plugin's `DisplayTitle` (for example `4K HDR 10 HEVC`) in both
/// `media_streams.title` and the stream details; it is the only descriptor such rows have.
fn emby_stored_stream_title(
    stream: &crate::application::catalog::CatalogStream,
    placeholder: &str,
) -> Option<String> {
    let stored = stream
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            stream
                .details
                .get("DisplayTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })?;
    (!stored.eq_ignore_ascii_case(placeholder)).then(|| stored.to_owned())
}

fn emby_stream_codec(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    stream
        .codec
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_uppercase)
}

/// Standard resolution bucket for a probed frame size. Widescreen crops (1920x800, 3840x1636)
/// keep the label of the container they were mastered for, so either dimension can promote it.
pub(in super::super) fn emby_video_resolution_label(width: i64, height: i64) -> Option<String> {
    let (width, height) = (width.max(0), height.max(0));
    if width == 0 && height == 0 {
        return None;
    }
    let bucket = |min_width: i64, min_height: i64| width >= min_width || height >= min_height;
    let label = if bucket(7600, 4300) {
        "4320p".to_owned()
    } else if bucket(3700, 2100) {
        "2160p".to_owned()
    } else if bucket(2500, 1400) {
        "1440p".to_owned()
    } else if bucket(1880, 1040) {
        "1080p".to_owned()
    } else if bucket(1240, 700) {
        "720p".to_owned()
    } else if height >= 560 {
        "576p".to_owned()
    } else if height >= 460 {
        "480p".to_owned()
    } else if height > 0 {
        format!("{height}p")
    } else {
        return None;
    };
    Some(label)
}

fn emby_stream_dimension(stream: &crate::application::catalog::CatalogStream, key: &str) -> i64 {
    stream
        .details
        .get(key)
        .and_then(emby_integer_value)
        .and_then(|value| value.as_i64())
        .unwrap_or(0)
}

fn emby_video_stream_title(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(resolution) = emby_video_resolution_label(
        emby_stream_dimension(stream, "Width"),
        emby_stream_dimension(stream, "Height"),
    ) {
        parts.push(resolution);
    }
    if let Some(codec) = emby_stream_codec(stream) {
        parts.push(codec);
    }
    if let Some(range) = stream.details.get("VideoRange").and_then(Value::as_str) {
        let range = emby_video_range(range);
        // Emby's own display titles leave the SDR default out; only flag real dynamic ranges.
        if !range.is_empty() && !range.eq_ignore_ascii_case("SDR") {
            parts.push(range);
        }
    }
    if let Some(depth) = stream
        .details
        .get("BitDepth")
        .and_then(emby_integer_value)
        .and_then(|value| value.as_i64())
        .filter(|value| *value > 0)
    {
        parts.push(format!("{depth}bit"));
    }
    if parts.is_empty() {
        return emby_stored_stream_title(stream, "Video");
    }
    Some(parts.join(" "))
}

fn emby_audio_stream_title(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(language) = emby_stream_display_language(stream) {
        parts.push(language);
    }
    if let Some(codec) = emby_stream_codec(stream) {
        parts.push(codec);
    }
    let mut channels = stream
        .details
        .get("Channels")
        .and_then(emby_integer_value)
        .and_then(|value| value.as_i64());
    if let Some(layout) = stream
        .details
        .get("ChannelLayout")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let layout = layout.split('(').next().unwrap_or(layout).trim();
        if !layout.is_empty() {
            channels = channels.or_else(|| emby_layout_channels(layout));
            parts.push(layout.to_owned());
        }
    } else if let Some(value) = channels {
        parts.push(format!("{value} channels"));
    }
    let legacy = emby_stored_stream_title(stream, "Audio");
    emby_join_legacy_title(&parts, legacy.as_deref(), channels)
}

fn emby_subtitle_stream_title(
    stream: &crate::application::catalog::CatalogStream,
) -> Option<String> {
    let language = emby_stream_display_language(stream);
    let codec = emby_stream_codec(stream);
    let markers = emby_subtitle_markers(stream);
    let legacy = emby_stored_stream_title(stream, "Subtitle");

    let mut parts = Vec::new();
    let mut legacy_merged = false;
    match language {
        Some(language) => parts.push(language),
        // A legacy row only carries the probe `DisplayTitle`; it is the only language hint, so
        // keep it as the label instead of stacking `Unknown` in front of it.
        None => match legacy.as_deref() {
            Some(legacy) => {
                parts.push(legacy.to_owned());
                legacy_merged = true;
            }
            None => parts.push("Unknown".to_owned()),
        },
    }
    if let Some(codec) = codec.as_deref()
        && !parts
            .iter()
            .any(|part| emby_codec_is_mentioned(&part.to_lowercase(), codec))
    {
        parts.push(format!("({codec})"));
    }
    for marker in markers {
        if !parts
            .iter()
            .any(|part| part.to_lowercase().contains(&marker.to_lowercase()))
        {
            parts.push(marker);
        }
    }
    if legacy_merged {
        return Some(parts.join(" "));
    }
    emby_join_legacy_title(&parts, legacy.as_deref(), None)
}

/// Track flags Hills and other clients expect to see spelled out in a subtitle label.
fn emby_subtitle_markers(stream: &crate::application::catalog::CatalogStream) -> Vec<String> {
    let mut markers = Vec::new();
    if stream.is_forced {
        markers.push("Forced".to_owned());
    }
    if stream
        .details
        .get("IsHearingImpaired")
        .and_then(emby_boolean_value)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        markers.push("SDH".to_owned());
    }
    markers
}

/// Probe display titles often use the short codec spelling (`SRT` for `subrip`); treat those as
/// already mentioned so a legacy label does not grow a second codec suffix.
fn emby_codec_is_mentioned(title_lower: &str, codec: &str) -> bool {
    let codec = codec.trim().to_lowercase();
    if codec.is_empty() {
        return false;
    }
    if title_lower.contains(&codec) {
        return true;
    }
    let alias = match codec.as_str() {
        "subrip" => "srt",
        "ass" | "ssa" => "ass",
        "webvtt" => "vtt",
        "hdmv_pgs_subtitle" => "pgs",
        "dvd_subtitle" => "dvdsub",
        "mov_text" => "tx3g",
        _ => return false,
    };
    title_lower.contains(alias)
}

/// Joins a composed descriptor with the legacy probe title, which used to be a full
/// `DisplayTitle` (`FLAC stereo (默认)`). When the legacy value already names every composed part
/// it is the richer label (`Chinese Simplified DTS-HD MA 7.1 (默认)` beats `Chinese Simplified DTS
/// 7.1`); otherwise only the legacy words that add information are appended, so markers such as
/// `(默认)` appear once instead of being stacked.
fn emby_join_legacy_title(
    parts: &[String],
    legacy: Option<&str>,
    channels: Option<i64>,
) -> Option<String> {
    let composed = parts.join(" ");
    let Some(legacy) = legacy.map(str::trim).filter(|value| !value.is_empty()) else {
        return (!composed.is_empty()).then_some(composed);
    };
    if composed.is_empty() {
        return Some(legacy.to_owned());
    }
    if emby_title_covers_every_part(legacy, parts, channels) {
        return Some(legacy.to_owned());
    }
    let composed_lower = composed.to_lowercase();
    let mut kept = Vec::new();
    let mut kept_lower: Vec<String> = Vec::new();
    for token in legacy.split_whitespace() {
        let normalized = emby_normalize_title_token(token);
        if normalized.is_empty() || kept_lower.contains(&normalized) {
            continue;
        }
        if composed_lower.contains(&normalized) {
            continue;
        }
        if let (Some(channels), Some(count)) = (channels, emby_layout_channels(&normalized))
            && count == channels
        {
            continue;
        }
        kept.push(token.to_owned());
        kept_lower.push(normalized);
    }
    if kept.is_empty() {
        return Some(composed);
    }
    Some(format!("{composed} {}", kept.join(" ")))
}

fn emby_title_covers_every_part(legacy: &str, parts: &[String], channels: Option<i64>) -> bool {
    if parts.is_empty() {
        return false;
    }
    let legacy_lower = legacy.to_lowercase();
    let legacy_tokens = legacy
        .split_whitespace()
        .map(emby_normalize_title_token)
        .collect::<Vec<_>>();
    parts.iter().all(|part| {
        let part = emby_normalize_title_token(part);
        if part.is_empty() || legacy_lower.contains(&part) {
            return true;
        }
        // `6 channels` is also covered by a layout word that implies six channels (`5.1`).
        let Some(count) = part
            .strip_suffix(" channels")
            .and_then(|count| count.trim().parse::<i64>().ok())
        else {
            return false;
        };
        channels == Some(count)
            && legacy_tokens
                .iter()
                .any(|token| emby_layout_channels(token) == Some(count))
    })
}

fn emby_normalize_title_token(token: &str) -> String {
    token
        .trim_matches(|character: char| {
            matches!(
                character,
                '(' | ')' | '（' | '）' | '[' | ']' | ',' | ';' | ':'
            )
        })
        .to_lowercase()
}

/// Channel count implied by a channel layout word, used to recognise that a legacy title already
/// carries the channel information the composed descriptor derived from `Channels`.
fn emby_layout_channels(value: &str) -> Option<i64> {
    match value.trim().to_ascii_lowercase().as_str() {
        "mono" | "1.0" => Some(1),
        "stereo" | "2.0" => Some(2),
        "2.1" | "3.0" => Some(3),
        "4.0" | "quad" => Some(4),
        "5.0" => Some(5),
        "5.1" => Some(6),
        "6.1" => Some(7),
        "7.1" => Some(8),
        _ => None,
    }
}

/// ISO 639-2 code, ISO 639-1/CJK aliases and English name for the languages Lux maps explicitly.
const EMBY_LANGUAGE_TABLE: &[(&str, &[&str], &str)] = &[
    ("eng", &["en"], "English"),
    (
        "chi",
        &[
            "zh", "zho", "chs", "cht", "zh-cn", "zh-tw", "zh-hk", "zh-hans", "zh-hant", "cmn",
            "yue",
        ],
        "Chinese",
    ),
    ("jpn", &["ja"], "Japanese"),
    ("kor", &["ko"], "Korean"),
    ("ara", &["ar"], "Arabic"),
    ("deu", &["de", "ger"], "German"),
    ("spa", &["es"], "Spanish"),
    ("fra", &["fr", "fre"], "French"),
    ("hin", &["hi"], "Hindi"),
    ("ind", &["id"], "Indonesian"),
    ("ita", &["it"], "Italian"),
    ("nld", &["nl", "dut"], "Dutch"),
    ("pol", &["pl"], "Polish"),
    ("por", &["pt"], "Portuguese"),
    ("rus", &["ru"], "Russian"),
    ("tha", &["th"], "Thai"),
    ("tur", &["tr"], "Turkish"),
    ("vie", &["vi"], "Vietnamese"),
    ("fin", &["fi"], "Finnish"),
    ("swe", &["sv"], "Swedish"),
    ("dan", &["da"], "Danish"),
    ("ell", &["el", "gre"], "Greek"),
    ("heb", &["he"], "Hebrew"),
    ("hun", &["hu"], "Hungarian"),
    ("ces", &["cs", "cze"], "Czech"),
    ("ron", &["ro", "rum"], "Romanian"),
    ("ukr", &["uk"], "Ukrainian"),
    ("nor", &["no", "nob", "nb"], "Norwegian"),
    ("hrv", &["hr"], "Croatian"),
    ("msa", &["ms", "may"], "Malay"),
    ("fil", &["tl"], "Filipino"),
    ("slk", &["sk", "slo"], "Slovak"),
];

/// Chinese variants keep the shared `chi` code in `Language` but need a script/region specific
/// name in `DisplayLanguage`, otherwise every Chinese track reads the same in Emby clients.
const EMBY_LANGUAGE_VARIANT_NAMES: &[(&[&str], &str)] = &[
    (&["zh-cn", "zh-sg", "zh-hans", "chs"], "中文（简体）"),
    (&["zh-tw", "zh-mo", "zh-hant", "cht"], "中文（繁体）"),
    (&["zh-hk", "yue"], "粤语"),
    (&["cmn"], "中文（普通话）"),
];

fn emby_language_entry(value: &str) -> Option<(&'static str, &'static str)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let value = value.to_ascii_lowercase();
    EMBY_LANGUAGE_TABLE
        .iter()
        .find_map(|(code, aliases, name)| {
            (*code == value || aliases.contains(&value.as_str())).then_some((*code, *name))
        })
}

/// Human readable language label for `DisplayLanguage` and stream `DisplayTitle`.
///
/// Probe metadata wins because it already carries the variant a plugin recognised; a language
/// code outside the table is kept verbatim instead of being guessed.
pub(super) fn emby_language_display(language: Option<&str>) -> Option<String> {
    let language = language?.trim();
    if language.is_empty() || language.eq_ignore_ascii_case("und") {
        return None;
    }
    let normalized = language.to_ascii_lowercase();
    if let Some((_, name)) = EMBY_LANGUAGE_VARIANT_NAMES
        .iter()
        .find(|(aliases, _)| aliases.contains(&normalized.as_str()))
    {
        return Some((*name).to_owned());
    }
    Some(
        emby_language_entry(language)
            .map(|(_, name)| name.to_owned())
            .unwrap_or_else(|| language.to_owned()),
    )
}

fn emby_stream_display_language(
    stream: &crate::application::catalog::CatalogStream,
) -> Option<String> {
    stream
        .details
        .get("DisplayLanguage")
        .and_then(Value::as_str)
        .and_then(|value| emby_language_display(Some(value)))
        .or_else(|| emby_language_display(stream.language.as_deref()))
}

/// Emby clients expect an ISO 639-2/B code in `Language`; values outside the table are kept
/// verbatim so unusual tracks are not mislabelled as undetermined.
pub(super) fn emby_language_code(language: Option<&str>) -> String {
    let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) else {
        return "und".to_owned();
    };
    if language.eq_ignore_ascii_case("und") {
        return "und".to_owned();
    }
    emby_language_entry(language)
        .map(|(code, _)| code.to_owned())
        .unwrap_or_else(|| language.to_owned())
}

/// Emby clients compare `VideoRange` against a fixed vocabulary (`SDR`, `HDR10`, `HDR10+`,
/// `HLG`, `Dolby Vision`); probe plugins report spellings such as `HDR 10`, so normalize the
/// known values and keep everything else verbatim instead of guessing.
pub(in super::super) fn emby_video_range(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let compact: String = value
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    match compact.to_ascii_lowercase().as_str() {
        "sdr" => "SDR".to_owned(),
        "hdr10" => "HDR10".to_owned(),
        "hdr10+" | "hdr10plus" => "HDR10+".to_owned(),
        "hlg" => "HLG".to_owned(),
        "dolbyvision" | "dovi" => "Dolby Vision".to_owned(),
        _ => value.to_owned(),
    }
}

pub(in super::super) fn normalize_emby_media_stream_detail(
    key: &str,
    value: &Value,
) -> Option<Value> {
    const INTEGER_FIELDS: [&str; 9] = [
        "BitRate",
        "BitDepth",
        "RefFrames",
        "Height",
        "Width",
        "Level",
        "Channels",
        "SampleRate",
        "AttachmentSize",
    ];
    const FLOAT_FIELDS: [&str; 2] = ["AverageFrameRate", "RealFrameRate"];
    const BOOLEAN_FIELDS: [&str; 3] = ["IsInterlaced", "IsHearingImpaired", "IsTextSubtitleStream"];

    if INTEGER_FIELDS
        .iter()
        .any(|field| key.eq_ignore_ascii_case(field))
    {
        return emby_integer_value(value);
    }
    if FLOAT_FIELDS
        .iter()
        .any(|field| key.eq_ignore_ascii_case(field))
    {
        return emby_frame_rate_value(value);
    }
    if BOOLEAN_FIELDS
        .iter()
        .any(|field| key.eq_ignore_ascii_case(field))
    {
        return emby_boolean_value(value);
    }
    if key.eq_ignore_ascii_case("VideoRange") {
        let Value::String(raw) = value else {
            return (!value.is_null()).then(|| value.clone());
        };
        let normalized = emby_video_range(raw);
        return (!normalized.is_empty()).then_some(Value::String(normalized));
    }
    // Emby clients render blank text as an empty line; probe plugins can store whitespace-only
    // values, so drop them instead of emitting `""`.
    if let Value::String(text) = value
        && text.trim().is_empty()
    {
        return None;
    }
    (!value.is_null()).then(|| value.clone())
}

pub(in super::super) fn emby_integer_value(value: &Value) -> Option<Value> {
    match value {
        Value::Number(value) if value.as_i64().is_some() => Some(Value::Number(value.clone())),
        Value::String(value) => value.trim().parse::<i64>().ok().map(Value::from),
        _ => None,
    }
}

pub(in super::super) fn emby_frame_rate_value(value: &Value) -> Option<Value> {
    let number = match value {
        Value::Number(value) => value.as_f64()?,
        Value::String(value) => {
            let value = value.trim();
            if let Some((numerator, denominator)) = value.split_once('/') {
                let numerator = numerator.trim().parse::<f64>().ok()?;
                let denominator = denominator.trim().parse::<f64>().ok()?;
                if denominator == 0.0 {
                    return None;
                }
                numerator / denominator
            } else {
                value.parse::<f64>().ok()?
            }
        }
        _ => return None,
    };
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    if number.fract() == 0.0 && number <= i64::MAX as f64 {
        return Some(Value::from(number as i64));
    }
    serde_json::Number::from_f64(number).map(Value::Number)
}

pub(in super::super) fn emby_boolean_value(value: &Value) -> Option<Value> {
    match value {
        Value::Bool(value) => Some(Value::Bool(*value)),
        Value::Number(value) => value.as_i64().map(|value| Value::Bool(value != 0)),
        Value::String(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(Value::Bool(true)),
            "false" | "0" | "no" => Some(Value::Bool(false)),
            _ => None,
        },
        _ => None,
    }
}

pub(in super::super) fn emby_library_view_json(
    library: &LibraryRecord,
    server_id: &str,
    child_count: i64,
) -> Value {
    let public_library_id = emby_public_id(&library.id.to_string());
    json!({
        "Name": library.name,
        "SortName": library.name,
        "Id": public_library_id.clone(),
        "ServerId": server_id,
        "Type": "CollectionFolder",
        "IsFolder": true,
        "MediaType": "Video",
        "CollectionType": emby_collection_type(library.kind),
        "ChildCount": child_count,
        "RecursiveItemCount": child_count,
        "PrimaryImageItemId": library.cover_image_tag.as_ref().map(|_| emby_public_id(&library.id.to_string())),
        "PrimaryImageTag": library.cover_image_tag,
        "ImageTags": library
            .cover_image_tag
            .as_ref()
            .map(|tag| json!({"Primary": tag}))
            .unwrap_or_else(|| json!({})),
        "BackdropImageTags": [],
        "UserData": {
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": false,
        },
    })
}

pub(in super::super) fn emby_source_needs_proxy_identity(
    source: &crate::application::catalog::CatalogSource,
) -> bool {
    source.source_kind == "STRM_URL"
        && source.external_url.as_deref().is_some_and(|target| {
            matches!(
                classify_strm_target(target).kind,
                StrmTargetKind::Url | StrmTargetKind::Path
            )
        })
}

pub(in super::super) fn emby_virtual_folder_json(
    view: &LibraryView,
    global_media_strategy: &MediaStrategySettings,
    resume_played_percent: i64,
    resume_min_ticks: i64,
    item_count: i64,
) -> Value {
    let media_strategy = view
        .library
        .media_strategy_json
        .as_deref()
        .and_then(|value| serde_json::from_str::<MediaStrategySettings>(value).ok())
        .unwrap_or_else(|| global_media_strategy.clone());
    let collection_type = emby_collection_type(view.library.kind);
    let public_library_id = emby_public_id(&view.library.id.to_string());
    json!({
        "Name": view.library.name,
        "Locations": view
            .roots
            .iter()
            .map(|root| root.display_path.to_string_lossy().to_string())
            .collect::<Vec<_>>(),
        "CollectionType": collection_type,
        "LibraryOptions": emby_virtual_folder_options_json(
            view,
            &media_strategy,
            resume_played_percent,
            resume_min_ticks,
        ),
        "Id": public_library_id.clone(),
        "Guid": public_library_id.clone(),
        "ItemId": public_library_id.clone(),
        "ItemCount": item_count,
        "PrimaryImageItemId": view
            .library
            .cover_image_tag
            .as_ref()
            .map(|_| public_library_id),
        "RefreshProgress": null,
        "RefreshStatus": "Idle",
    })
}

pub(super) fn emby_selectable_media_folder_json(view: &LibraryView) -> Value {
    let public_library_id = emby_public_id(&view.library.id.to_string());
    json!({
        "Name": view.library.name,
        "Id": public_library_id.clone(),
        "Guid": public_library_id,
        "SubFolders": view.roots.iter().map(|root| json!({
            "Name": root
                .display_path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(&view.library.name),
            "Id": emby_public_id(&root.id.to_string()),
            "Path": root.display_path.to_string_lossy(),
            "IsUserAccessConfigurable": true,
        })).collect::<Vec<_>>(),
        "IsUserAccessConfigurable": true,
    })
}

pub(in super::super) fn emby_virtual_folder_options_json(
    view: &LibraryView,
    media_strategy: &MediaStrategySettings,
    resume_played_percent: i64,
    resume_min_ticks: i64,
) -> Value {
    let collection_type = emby_collection_type(view.library.kind);
    let type_options = match view.library.kind {
        LibraryKind::Movie => vec![emby_library_type_options_json("Movie", media_strategy)],
        LibraryKind::Series => vec![emby_library_type_options_json("Series", media_strategy)],
        LibraryKind::Mixed => vec![
            emby_library_type_options_json("Movie", media_strategy),
            emby_library_type_options_json("Series", media_strategy),
        ],
        _ => Vec::new(),
    };
    json!({
        "EnableArchiveMediaFiles": false,
        "EnablePhotos": false,
        "EnableRealtimeMonitor": true,
        "EnableChapterImageExtraction": false,
        "ExtractChapterImagesDuringLibraryScan": false,
        "DownloadImagesInAdvance": false,
        "PathInfos": view.roots.iter().map(|root| json!({
            "Path": root.display_path.to_string_lossy().to_string(),
            "NetworkPath": "",
        })).collect::<Vec<_>>(),
        "SaveLocalMetadata": true,
        "SaveLocalThumbnailSets": false,
        "ImportMissingEpisodes": false,
        "EnableAutomaticSeriesGrouping": false,
        "EnableEmbeddedTitles": false,
        "EnableAudioResume": false,
        "AutomaticRefreshIntervalDays": 0,
        "PreferredMetadataLanguage": media_strategy.metadata_language,
        "ContentType": collection_type,
        "MetadataCountryCode": media_strategy.region,
        "SeasonZeroDisplayName": "Specials",
        "MetadataSavers": ["Nfo"],
        "DisabledLocalMetadataReaders": [],
        "LocalMetadataReaderOrder": ["Nfo"],
        "DisabledSubtitleFetchers": [],
        "SubtitleFetcherOrder": [],
        "SkipSubtitlesIfEmbeddedSubtitlesPresent": true,
        "SkipSubtitlesIfAudioTrackMatches": false,
        "SubtitleDownloadLanguages": media_strategy
            .subtitles
            .languages
            .iter()
            .map(|language| emby_subtitle_language_code(language))
            .collect::<Vec<_>>(),
        "RequirePerfectSubtitleMatch": false,
        "SaveSubtitlesWithMedia": false,
        "ForcedSubtitlesOnly": media_strategy.subtitles.forced_only,
        "TypeOptions": type_options,
        "CollapseSingleItemFolders": false,
        "MinResumePct": 0,
        "MaxResumePct": resume_played_percent,
        "MinResumeDurationSeconds": resume_min_ticks
            .max(0)
            .saturating_add(9_999_999)
            / 10_000_000,
        "ThumbnailImagesIntervalSeconds": 0,
    })
}

/// Emby clients expect a `MinWidth` on every image option. Lux no longer has a global
/// minimum download width (width filtering moved to the scrapers), so the key is kept
/// for wire compatibility with the fixed value `0` ("no minimum").
const EMBY_IMAGE_OPTION_MIN_WIDTH: i64 = 0;

pub(in super::super) fn emby_library_type_options_json(
    item_type: &str,
    media_strategy: &MediaStrategySettings,
) -> Value {
    let mut image_options = Vec::new();
    if media_strategy.images.poster {
        image_options.push(json!({
            "Type": "Primary",
            "Limit": 1,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }
    if media_strategy.images.artwork {
        image_options.push(json!({
            "Type": "Art",
            "Limit": 1,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }
    if media_strategy.images.banner {
        image_options.push(json!({
            "Type": "Banner",
            "Limit": 1,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }
    if media_strategy.images.logo {
        image_options.push(json!({
            "Type": "Logo",
            "Limit": 1,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }
    if media_strategy.images.thumbnail {
        image_options.push(json!({
            "Type": "Thumb",
            "Limit": 1,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }
    if media_strategy.images.disc {
        image_options.push(json!({
            "Type": "Disc",
            "Limit": 1,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }
    if media_strategy.images.backdrop && media_strategy.images.max_backdrop_count > 0 {
        image_options.push(json!({
            "Type": "Backdrop",
            "Limit": media_strategy.images.max_backdrop_count,
            "MinWidth": EMBY_IMAGE_OPTION_MIN_WIDTH,
        }));
    }

    json!({
        "Type": item_type,
        "MetadataFetchers": [],
        "MetadataFetcherOrder": [],
        "ImageFetchers": [],
        "ImageFetcherOrder": [],
        "ImageOptions": image_options,
    })
}

pub(in super::super) fn emby_subtitle_language_code(language: &str) -> String {
    match language.split('-').next().unwrap_or(language) {
        "zh" => "chi".to_owned(),
        "en" => "eng".to_owned(),
        "ja" => "jpn".to_owned(),
        "ko" => "kor".to_owned(),
        "fr" => "fra".to_owned(),
        "de" => "deu".to_owned(),
        "es" => "spa".to_owned(),
        "it" => "ita".to_owned(),
        "ru" => "rus".to_owned(),
        _ => language.to_owned(),
    }
}

pub(in super::super) fn emby_collection_type(kind: LibraryKind) -> Option<&'static str> {
    match kind {
        LibraryKind::Movie => Some("movies"),
        LibraryKind::Series => Some("tvshows"),
        LibraryKind::Mixed => None,
        LibraryKind::HomeVideos => Some("homevideos"),
    }
}

pub(in super::super) fn emby_item_type(item_type: &str) -> &'static str {
    match item_type {
        "MOVIE" => "Movie",
        "SERIES" => "Series",
        "SEASON" => "Season",
        "EPISODE" => "Episode",
        "BOX_SET" => "BoxSet",
        "VIDEO" => "Video",
        _ => "Folder",
    }
}

pub(in super::super) fn emby_stream_type(stream_type: &str) -> &'static str {
    match stream_type {
        "VIDEO" => "Video",
        "AUDIO" => "Audio",
        "SUBTITLE" => "Subtitle",
        _ => "Unknown",
    }
}
