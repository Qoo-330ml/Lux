use super::*;

pub(super) struct EmbyTranscodingUrlOptions<'a> {
    pub(super) request: &'a EmbyPlaybackInfoRequest,
    pub(super) hls: HlsStartOptions,
    pub(super) device_id: &'a str,
}

pub(super) fn emby_transcoding_url(
    service: &WebPlaybackSessionService,
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    session: &CreatedWebPlaybackSession,
    options: EmbyTranscodingUrlOptions<'_>,
) -> Option<String> {
    let request = options.request;
    let segment_container = options.hls.segment_container;
    let start_time_ticks = options.hls.start_time_ticks;
    let device_id = options.device_id;
    let signature = service.sign_resource(
        &session.id,
        &emby_hls_resource(segment_container, "index.m3u8"),
        web_playback_resource_expiry(),
    )?;
    let public_item_id = emby_public_id(item_id);
    let tier = match &session.plan {
        WebPlaybackPlan::ServerHls { tier } => *tier,
        _ => ServerTier::SoftwareTranscode,
    };
    let hls_profile = request.device_profile.as_ref().and_then(|profile| {
        profile.transcoding_profiles.iter().find(|profile| {
            is_video_profile(profile.profile_type.as_deref()) && is_hls_profile(profile)
        })
    });
    let video_codec = hls_profile
        .and_then(|profile| first_profile_value(profile.video_codec.as_deref()))
        .or_else(|| {
            (tier != ServerTier::HardwareTranscode && tier != ServerTier::SoftwareTranscode)
                .then(|| source_stream_codec(source, "VIDEO").map(str::to_owned))
                .flatten()
        })
        .unwrap_or_else(|| "h264".to_owned());
    let audio_codec = hls_profile
        .and_then(|profile| first_profile_value(profile.audio_codec.as_deref()))
        .or_else(|| {
            (tier != ServerTier::AudioTranscode
                && tier != ServerTier::HardwareTranscode
                && tier != ServerTier::SoftwareTranscode)
                .then(|| source_stream_codec(source, "AUDIO").map(str::to_owned))
                .flatten()
        })
        .unwrap_or_else(|| "aac".to_owned());
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("DeviceId", device_id);
    query.append_pair("MediaSourceId", &source.id);
    query.append_pair("PlaySessionId", &session.play_session_id);
    query.append_pair("VideoCodec", &video_codec);
    query.append_pair("AudioCodec", &audio_codec);
    if let Some(video_bitrate) = emby_transcoding_video_bitrate(source, request) {
        query.append_pair("VideoBitrate", &video_bitrate.to_string());
    }
    if let Some(audio_bitrate) = emby_transcoding_audio_bitrate(source, tier) {
        query.append_pair("AudioBitrate", &audio_bitrate.to_string());
    }
    let audio_stream_index = request
        .audio_stream_index
        .or_else(|| source_stream_index(source, "AUDIO"))
        .unwrap_or(-1);
    query.append_pair("AudioStreamIndex", &audio_stream_index.to_string());
    if let Some(subtitle_stream_index) = request.subtitle_stream_index {
        query.append_pair("SubtitleStreamIndex", &subtitle_stream_index.to_string());
    }
    if let Some(max_audio_channels) = request
        .max_audio_channels
        .or_else(|| hls_profile.and_then(|profile| profile.max_audio_channels))
    {
        query.append_pair(
            "TranscodingMaxAudioChannels",
            &max_audio_channels.to_string(),
        );
    }
    if let Some(start_time_ticks) = start_time_ticks.filter(|ticks| *ticks > 0) {
        query.append_pair("StartTimeTicks", &start_time_ticks.to_string());
    }
    query.append_pair("SegmentContainer", segment_container.emby_container());
    query.append_pair("MinSegments", "1");
    query.append_pair("BreakOnNonKeyFrames", "True");
    query.append_pair("TranscodeReasons", emby_transcode_reason(request, source));
    query.append_pair("luxPlaybackSessionId", &session.id);
    query.append_pair("luxPlaybackExpires", &signature.expires_at.to_string());
    query.append_pair("luxPlaybackSignature", &signature.signature);
    Some(format!(
        "/Videos/{public_item_id}/master.m3u8?{}",
        query.finish()
    ))
}

pub(super) fn emby_playback_device_id(headers: &HeaderMap, raw_query: &RawQuery) -> String {
    let query_device_id = raw_query.0.as_deref().and_then(|raw_query| {
        url::form_urlencoded::parse(raw_query.as_bytes()).find_map(|(name, value)| {
            name.eq_ignore_ascii_case("DeviceId")
                .then(|| non_empty_device_id(value.as_ref()))
                .flatten()
        })
    });
    query_device_id
        .or_else(|| {
            ["X-Emby-Device-Id", "X-MediaBrowser-Device-Id"]
                .into_iter()
                .find_map(|name| {
                    headers
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .and_then(non_empty_device_id)
                })
        })
        .or_else(|| non_empty_device_id(&emby_device_info_from_headers(headers).device_id))
        .unwrap_or_else(|| "unknown".to_owned())
}

pub(super) fn non_empty_device_id(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.chars().count() <= 128).then(|| value.to_owned())
}

pub(super) fn non_empty_profile_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn first_profile_value(value: Option<&str>) -> Option<String> {
    non_empty_profile_value(value)?
        .split(',')
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn source_stream_codec<'a>(
    source: &'a crate::application::catalog::CatalogSource,
    stream_type: &str,
) -> Option<&'a str> {
    source
        .streams
        .iter()
        .find(|stream| stream.stream_type.eq_ignore_ascii_case(stream_type))
        .and_then(|stream| non_empty_profile_value(stream.codec.as_deref()))
}

fn source_stream_index(
    source: &crate::application::catalog::CatalogSource,
    stream_type: &str,
) -> Option<i64> {
    source
        .streams
        .iter()
        .find(|stream| stream.stream_type.eq_ignore_ascii_case(stream_type) && stream.is_default)
        .or_else(|| {
            source
                .streams
                .iter()
                .find(|stream| stream.stream_type.eq_ignore_ascii_case(stream_type))
        })
        .map(|stream| stream.index)
}

fn stream_detail_i64(
    stream: &crate::application::catalog::CatalogStream,
    name: &str,
) -> Option<i64> {
    stream
        .details
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| match value {
            Value::Number(value) => value.as_i64(),
            Value::String(value) => value.trim().parse::<i64>().ok(),
            _ => None,
        })
        .filter(|value| *value > 0)
}

pub(super) fn emby_transcoding_video_bitrate(
    source: &crate::application::catalog::CatalogSource,
    request: &EmbyPlaybackInfoRequest,
) -> Option<i64> {
    let bitrate = source.bitrate.filter(|value| *value > 0)?;
    Some(
        request
            .effective_max_streaming_bitrate()
            .filter(|value| *value > 0)
            .map_or(bitrate, |limit| bitrate.min(limit)),
    )
}

fn emby_transcoding_audio_bitrate(
    source: &crate::application::catalog::CatalogSource,
    tier: ServerTier,
) -> Option<i64> {
    if matches!(
        tier,
        ServerTier::AudioTranscode | ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    ) {
        return Some(192_000);
    }
    source
        .streams
        .iter()
        .filter(|stream| stream.stream_type.eq_ignore_ascii_case("AUDIO"))
        .find_map(|stream| stream_detail_i64(stream, "BitRate"))
}

/// The output description for a Lux Web HLS session.
///
/// Copied tracks (remux and audio-transcode) intentionally leave their codec empty: the Web
/// session row does not duplicate the source streams, and the player reads those from the media
/// source. Only codecs the server actually re-encodes are asserted here.
/// The video bitrate a plan is started with, or `None` when its output copies the source track.
///
/// Only tiers 3 and 4 re-encode video, and only they are started with `-b:v`; everything else keeps
/// the source bitrate and must not claim a target of its own.
pub(super) fn web_output_video_bitrate(
    tier: ServerTier,
    requested_bitrate_bps: Option<i64>,
    admin_video_bitrate_cap: i64,
) -> Option<i64> {
    match tier {
        ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode => {
            effective_video_bitrate(requested_bitrate_bps, admin_video_bitrate_cap)
        }
        ServerTier::Direct | ServerTier::Remux | ServerTier::AudioTranscode => None,
    }
}

pub(super) fn web_transcoding_output(
    tier: ServerTier,
    segment_container: HlsSegmentContainer,
    target_video_bitrate_bps: Option<i64>,
) -> WebPlaybackTranscodingDetails {
    let video_transcoded = matches!(
        tier,
        ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    );
    let audio_transcoded = matches!(
        tier,
        ServerTier::AudioTranscode | ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    );
    WebPlaybackTranscodingDetails {
        video_codec: video_transcoded.then(|| "h264".to_owned()),
        audio_codec: audio_transcoded.then(|| "aac".to_owned()),
        // Only a ceiling the server had to honour states an output bitrate; a transcode without
        // one keeps the previous behaviour of leaving it unset, and a copied track keeps the
        // source bitrate instead of a target of its own.
        video_bitrate: if video_transcoded {
            target_video_bitrate_bps
        } else {
            None
        },
        audio_bitrate: audio_transcoded.then_some(192_000),
        transcoding_container: Some(segment_container.emby_container().to_owned()),
    }
}

pub(super) fn emby_transcoding_output(
    source: &crate::application::catalog::CatalogSource,
    request: &EmbyPlaybackInfoRequest,
    tier: ServerTier,
    segment_container: HlsSegmentContainer,
) -> WebPlaybackTranscodingDetails {
    let video_transcoded = matches!(
        tier,
        ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    );
    let audio_transcoded = matches!(
        tier,
        ServerTier::AudioTranscode | ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode
    );
    WebPlaybackTranscodingDetails {
        video_codec: if video_transcoded {
            Some("h264".to_owned())
        } else {
            source_stream_codec(source, "VIDEO").map(str::to_owned)
        },
        audio_codec: if audio_transcoded {
            Some("aac".to_owned())
        } else {
            source_stream_codec(source, "AUDIO").map(str::to_owned)
        },
        video_bitrate: if video_transcoded {
            emby_transcoding_video_bitrate(source, request)
        } else {
            None
        },
        audio_bitrate: emby_transcoding_audio_bitrate(source, tier),
        transcoding_container: Some(segment_container.emby_container().to_owned()),
    }
}

fn emby_transcode_reason(
    request: &EmbyPlaybackInfoRequest,
    source: &crate::application::catalog::CatalogSource,
) -> &'static str {
    if request.source_exceeds_streaming_bitrate(source) {
        "ContainerBitrateExceedsLimit"
    } else if request.device_profile.as_ref().is_some_and(|profile| {
        profile.direct_play_compatibility(source) == EmbyProfileCompatibility::Incompatible
    }) {
        "ContainerNotSupported"
    } else {
        "DirectPlayError"
    }
}

pub(super) fn emby_hls_asset_kind(asset: &str) -> &'static str {
    match asset {
        "index.m3u8" => "manifest",
        "init.mp4" => "initialization",
        value if is_emby_logical_init_asset(value) => "initialization",
        value if is_emby_generation_init_asset(value) => "initialization",
        value if is_emby_segment_asset(value) => "segment",
        value if is_emby_generation_segment_asset(value) => "segment",
        _ => "other",
    }
}

fn record_emby_hls_asset_response(
    method: &Method,
    public_item_id: &str,
    session_id: Option<&str>,
    asset: &str,
    status: StatusCode,
    duration_ms: u128,
) {
    let asset_kind = emby_hls_asset_kind(asset);
    if !matches!(asset_kind, "manifest" | "initialization") && status.is_success() {
        return;
    }
    let session_id_prefix = session_id
        .map(playback_identifier_prefix)
        .unwrap_or_else(|| "missing".to_owned());
    let duration_ms = u64::try_from(duration_ms).unwrap_or(u64::MAX);
    if status.is_success() {
        tracing::info!(
            event = "emby_hls_asset_request",
            method = %method,
            item_id_prefix = %playback_identifier_prefix(public_item_id),
            session_id_prefix = %session_id_prefix,
            asset_kind,
            status_code = status.as_u16(),
            duration_ms,
            "served Emby HLS asset"
        );
    } else {
        tracing::warn!(
            event = "emby_hls_asset_request",
            method = %method,
            item_id_prefix = %playback_identifier_prefix(public_item_id),
            session_id_prefix = %session_id_prefix,
            asset_kind,
            status_code = status.as_u16(),
            duration_ms,
            "Emby HLS asset request failed"
        );
    }
}

struct EmbyManifestRewriteOptions<'a> {
    item_id: &'a str,
    source_id: &'a str,
    session_id: &'a str,
    play_session_id: &'a str,
    segment_container: HlsSegmentContainer,
    expires_at: i64,
}

fn rewrite_emby_vod_manifest(
    service: &WebPlaybackSessionService,
    manifest: &str,
    options: EmbyManifestRewriteOptions<'_>,
) -> Option<String> {
    let public_item_id = emby_public_id(options.item_id);
    let encoded_play_session_id = percent_encode_filename(options.play_session_id);
    let container = options.segment_container.emby_container();
    let url_prefix = format!(
        "/Videos/{public_item_id}/transcoding/{}/",
        options.session_id
    );
    let url_suffix = format!(
        "?MediaSourceId={}&PlaySessionId={encoded_play_session_id}&SegmentContainer={container}&luxPlaybackExpires={}&luxPlaybackSignature=",
        options.source_id, options.expires_at,
    );
    // Size the buffer up front so a 4-hour fMP4 VOD manifest (3,600 segments + 3,600 init maps)
    // is built in one allocation without thousands of intermediate String rewrites.
    let per_asset_overhead = url_prefix.len() + url_suffix.len() + 48;
    let estimated_assets = manifest.bytes().filter(|&b| b == b'\n').count() + 2;
    let mut output = String::with_capacity(
        manifest
            .len()
            .saturating_add(estimated_assets.saturating_mul(per_asset_overhead)),
    );
    let prepared_signer =
        service.prepare_resource_signer(options.session_id, options.expires_at)?;
    let mut resource_buf = String::with_capacity(4 + container.len() + 1 + 32);
    resource_buf.push_str("hls:");
    resource_buf.push_str(container);
    resource_buf.push(':');
    let resource_prefix_len = resource_buf.len();

    let mut write_signed_url = |out: &mut String, asset: &str| {
        resource_buf.truncate(resource_prefix_len);
        resource_buf.push_str(asset);
        out.push_str(&url_prefix);
        out.push_str(asset);
        out.push_str(&url_suffix);
        prepared_signer.sign_into(&resource_buf, out);
    };

    for line in manifest.lines() {
        if let Some(uri_start) = line.find("URI=\"") {
            let value_start = uri_start + 5;
            let value_end = line[value_start..].find('\"')? + value_start;
            let asset = &line[value_start..value_end];
            output.push_str(&line[..value_start]);
            write_signed_url(&mut output, asset);
            output.push_str(&line[value_end..]);
        } else {
            let trimmed = line.trim();
            if !trimmed.starts_with('#') && !trimmed.is_empty() {
                let leading_len = line.len() - line.trim_start().len();
                let asset_end = leading_len + trimmed.len();
                output.push_str(&line[..leading_len]);
                write_signed_url(&mut output, trimmed);
                output.push_str(&line[asset_end..]);
            } else {
                output.push_str(line);
            }
        }
        output.push('\n');
    }
    Some(output)
}

fn emby_hls_resource(segment_container: HlsSegmentContainer, asset: &str) -> String {
    format!("hls:{}:{asset}", segment_container.emby_container())
}

#[derive(Default)]
struct EmbyTranscodingQuery {
    media_source_id: Option<String>,
    play_session_id: Option<String>,
    playback_session_id: Option<String>,
    segment_container: Option<String>,
    expires: Option<i64>,
    signature: Option<String>,
}

fn emby_transcoding_query_from_raw(raw_query: RawQuery) -> EmbyTranscodingQuery {
    let mut query = EmbyTranscodingQuery::default();
    let Some(raw_query) = raw_query.0 else {
        return query;
    };
    for (name, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        if query.media_source_id.is_none()
            && (name.eq_ignore_ascii_case("MediaSourceId")
                || name.eq_ignore_ascii_case("mediaSourceId"))
        {
            query.media_source_id = Some(value.into_owned());
        } else if query.play_session_id.is_none()
            && (name.eq_ignore_ascii_case("PlaySessionId")
                || name.eq_ignore_ascii_case("playSessionId"))
        {
            query.play_session_id = Some(value.into_owned());
        } else if query.playback_session_id.is_none()
            && name.eq_ignore_ascii_case("luxPlaybackSessionId")
        {
            query.playback_session_id = Some(value.into_owned());
        } else if query.segment_container.is_none() && name.eq_ignore_ascii_case("SegmentContainer")
        {
            query.segment_container = Some(value.into_owned());
        } else if query.expires.is_none() && name.eq_ignore_ascii_case("luxPlaybackExpires") {
            query.expires = value.parse().ok();
        } else if query.signature.is_none() && name.eq_ignore_ascii_case("luxPlaybackSignature") {
            query.signature = Some(value.into_owned());
        }
    }
    query
}

fn emby_transcoding_session_id(query: &EmbyTranscodingQuery) -> Option<&str> {
    query
        .playback_session_id
        .as_deref()
        .or_else(|| query.play_session_id.as_deref()?.strip_prefix("lux-emby:"))
}

pub(super) fn emby_transcode_session_id_from_play_session(value: &str) -> Option<&str> {
    value.strip_prefix("lux-emby:")
}

pub(in super::super) async fn emby_transcoding_master(
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let started = std::time::Instant::now();
    let query = emby_transcoding_query_from_raw(raw_query);
    let session_id = emby_transcoding_session_id(&query);
    let method_for_log = method.clone();
    let response = if let Some(session_id) = session_id {
        serve_emby_transcoding_asset(
            &headers,
            method,
            &item_id,
            session_id,
            "index.m3u8",
            &query,
            &state,
        )
        .await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    };
    record_emby_hls_asset_response(
        &method_for_log,
        &item_id,
        session_id,
        "index.m3u8",
        response.status(),
        started.elapsed().as_millis(),
    );
    response
}

pub(in super::super) async fn emby_transcoding_asset(
    headers: HeaderMap,
    method: Method,
    Path((item_id, session_id, asset)): Path<(String, String, String)>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let started = std::time::Instant::now();
    let query = emby_transcoding_query_from_raw(raw_query);
    let method_for_log = method.clone();
    let response = serve_emby_transcoding_asset(
        &headers,
        method,
        &item_id,
        &session_id,
        &asset,
        &query,
        &state,
    )
    .await;
    record_emby_hls_asset_response(
        &method_for_log,
        &item_id,
        Some(&session_id),
        &asset,
        response.status(),
        started.elapsed().as_millis(),
    );
    response
}

async fn serve_emby_transcoding_asset(
    headers: &HeaderMap,
    method: Method,
    public_item_id: &str,
    session_id: &str,
    asset: &str,
    query: &EmbyTranscodingQuery,
    state: &ReadyAppState,
) -> Response {
    let Some(expires_at) = query.expires else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(signature) = query.signature.as_deref() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let service = state.web_playback();
    let Some(segment_container_value) = query.segment_container.as_deref() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(segment_container) = normalize_hls_segment_container(segment_container_value) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let resource = emby_hls_resource(segment_container, asset);
    let Ok(verified) =
        service.verify_resource_signature(session_id, &resource, expires_at, signature)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let client_ip = match super::request_access_ip(headers, state).await {
        Ok(client_ip) => client_ip,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let authorized = match service
        .authorize_verified_resource_with_ip(verified, client_ip)
        .await
    {
        Ok(authorized) => authorized,
        Err(error) => return emby_playback_session_error_status(error).into_response(),
    };
    let AuthorizedWebPlaybackResource {
        session,
        policy: admission_policy,
        user,
    } = authorized;
    if session.plan != "SERVER_HLS"
        || emby_internal_id(public_item_id) != session.item_id
        || query
            .media_source_id
            .as_deref()
            .is_some_and(|source_id| session.media_source_id.as_deref() != Some(source_id))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let is_remote = state.remote_access.is_remote_address(client_ip);
    if let Err(status) = playback_resource_principal_from_state(&session, user, is_remote) {
        return status.into_response();
    }
    match service.hls_segment_container(session_id).await {
        Ok(actual) if actual == segment_container => {}
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => return emby_playback_session_error_status(error).into_response(),
    }
    let Some(source_id) = session.media_source_id.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if asset == "index.m3u8" {
        let manifest = match service.hls_vod_manifest(session_id).await {
            Ok(Some(manifest)) => manifest,
            Ok(None) => {
                let path = match service.wait_for_hls_manifest(session_id).await {
                    Ok(path) => path,
                    Err(error) => {
                        return emby_playback_session_error_status(error).into_response();
                    }
                };
                let Ok(bytes) = fs::read(path).await else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let Ok(manifest) = String::from_utf8(bytes) else {
                    return StatusCode::BAD_GATEWAY.into_response();
                };
                manifest
            }
            Err(error) => return emby_playback_session_error_status(error).into_response(),
        };
        let Some(manifest) = rewrite_emby_vod_manifest(
            service,
            &manifest,
            EmbyManifestRewriteOptions {
                item_id: &session.item_id,
                source_id,
                session_id: &session.id,
                play_session_id: &session.play_session_id,
                segment_container,
                expires_at: web_playback_resource_expiry(),
            },
        ) else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        if method == Method::GET
            && let Err(response) = admit_web_playback_hls_request(
                headers,
                service,
                &session,
                admission_policy.as_ref(),
            )
            .await
        {
            return *response;
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header("Cache-Control", "private, no-store")
            .header("Content-Type", "application/vnd.apple.mpegurl")
            .header("Content-Length", manifest.len())
            .body(if method == Method::HEAD {
                Body::empty()
            } else {
                Body::from(manifest)
            })
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let path = match service.wait_for_hls_asset(session_id, asset).await {
        Ok(path) => path,
        Err(error) => return emby_playback_session_error_status(error).into_response(),
    };
    let content_type = if asset.ends_with(".ts") {
        "video/mp2t"
    } else if asset.ends_with(".m4s") || asset.ends_with(".mp4") {
        "video/mp4"
    } else {
        "application/octet-stream"
    };
    if method == Method::HEAD {
        let (quota_result, metadata_result) =
            tokio::join!(service.hls_within_quota(session_id), fs::metadata(&path));
        match quota_result {
            Ok(true) => {}
            Ok(false) => {
                let _ = service.stop(session_id, &session.user_id).await;
                return StatusCode::INSUFFICIENT_STORAGE.into_response();
            }
            Err(error) => return emby_playback_session_error_status(error).into_response(),
        }
        let metadata = match metadata_result {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header("Cache-Control", "private, no-store")
            .header("Content-Type", content_type)
            .header("Content-Length", metadata.len())
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    if method == Method::GET
        && let Err(response) =
            admit_web_playback_hls_request(headers, service, &session, admission_policy.as_ref())
                .await
    {
        return *response;
    }
    let (quota_result, opened_result) = tokio::join!(
        service.hls_within_quota(session_id),
        tokio::task::spawn_blocking(move || -> std::io::Result<(std::fs::File, u64)> {
            let file = std::fs::File::open(&path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "HLS asset is not a regular file",
                ));
            }
            Ok((file, metadata.len()))
        })
    );
    match quota_result {
        Ok(true) => {}
        Ok(false) => {
            let _ = service.stop(session_id, &session.user_id).await;
            return StatusCode::INSUFFICIENT_STORAGE.into_response();
        }
        Err(error) => return emby_playback_session_error_status(error).into_response(),
    }
    let (file, content_length) = match opened_result {
        Ok(Ok(opened)) => opened,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let body = crate::api::buffered_reader_body(
        fs::File::from_std(file),
        content_length,
        crate::api::MEDIA_STREAM_BUFFER_BYTES,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("Cache-Control", "private, no-store")
        .header("Content-Type", content_type)
        .header("Content-Length", content_length)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) fn is_emby_generation_init_asset(asset: &str) -> bool {
    asset
        .strip_prefix("generation_")
        .and_then(|value| value.strip_suffix("_init.mp4"))
        .is_some_and(|generation| {
            generation.len() == 6 && generation.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn is_emby_generation_segment_asset(asset: &str) -> bool {
    let Some(value) = asset.strip_prefix("generation_") else {
        return false;
    };
    let Some((generation, segment)) = value.split_once("_segment_") else {
        return false;
    };
    generation.len() == 6
        && generation.bytes().all(|byte| byte.is_ascii_digit())
        && (segment
            .strip_suffix(".m4s")
            .or_else(|| segment.strip_suffix(".ts")))
        .is_some_and(|value| value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_emby_segment_asset(asset: &str) -> bool {
    asset.starts_with("segment_") && (asset.ends_with(".m4s") || asset.ends_with(".ts"))
}

fn is_emby_logical_init_asset(asset: &str) -> bool {
    let Some(value) = asset
        .strip_prefix("init_")
        .and_then(|value| value.strip_suffix(".mp4"))
    else {
        return false;
    };
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod manifest_rewrite_tests {
    use super::*;

    #[tokio::test]
    async fn rewrite_emby_vod_manifest_matches_generic_rewriter_byte_for_byte()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = crate::storage::Database::connect(&config).await?;
        let service = WebPlaybackSessionService::new(database, config.config_dir);
        let item_id = uuid::Uuid::now_v7().to_string();
        let source_id = "source-abc";
        let session_id = "session-123";
        let play_session_id = "lux-emby:session-123 with space";
        let expires_at = 1_900_000_000_i64;
        let manifest = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXT-X-MAP:URI=\"init_000000.mp4\"\n#EXTINF:4.000000,\nsegment_000000.m4s\n\
#EXT-X-MAP:URI=\"init_000001.mp4\"\n#EXTINF:4.000000,\n  segment_000001.m4s  \n\
#EXT-X-ENDLIST\n";

        let expected = rewrite_hls_manifest(manifest, |asset| {
            let resource = emby_hls_resource(HlsSegmentContainer::FragmentedMp4, asset);
            let signature = service.sign_resource(session_id, &resource, expires_at)?;
            Some(format!(
                "/Videos/{}/transcoding/{}/{}?MediaSourceId={}&PlaySessionId={}&SegmentContainer={}&luxPlaybackExpires={}&luxPlaybackSignature={}",
                emby_public_id(&item_id),
                session_id,
                asset,
                source_id,
                percent_encode_filename(play_session_id),
                HlsSegmentContainer::FragmentedMp4.emby_container(),
                signature.expires_at,
                signature.signature,
            ))
        })
        .ok_or("generic manifest rewrite failed")?;

        let actual = rewrite_emby_vod_manifest(
            &service,
            manifest,
            EmbyManifestRewriteOptions {
                item_id: &item_id,
                source_id,
                session_id,
                play_session_id,
                segment_container: HlsSegmentContainer::FragmentedMp4,
                expires_at,
            },
        )
        .ok_or("fast manifest rewrite failed")?;

        assert_eq!(actual, expected);
        service.shutdown().await;
        Ok(())
    }
}
