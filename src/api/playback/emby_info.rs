use super::*;

pub(in super::super) async fn emby_playback_info(
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let force_transcode = method == Method::POST && emby_force_transcode_from_raw(&raw_query);
    let mut request = match parse_emby_playback_info_request(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    request.apply_query_parameters(&raw_query);
    let device_id = emby_playback_device_id(&headers, &raw_query);
    let query = emby_stream_query_from_raw(raw_query);
    let standard_api_key =
        standard_emby_playback_api_key(&headers, query.api_key.as_deref(), &state).await;
    let (user, client_ip) =
        match require_emby_user_with_ip(&headers, &state, query.api_key.as_deref()).await {
            Ok(resolved) => resolved,
            Err(status) => return status.into_response(),
        };
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id)
    {
        return Json(json!({
            "MediaSources": [],
            "PlaySessionId": format!("virtual-{}", virtual_id.to_emby_id()),
        }))
        .into_response();
    }
    let internal_item_id = emby_internal_id(&item_id);
    let item = match catalog.find_item(principal, &internal_item_id).await {
        Ok(Some(item)) => item,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let (playback_items, preferred_source_item_id, preferred_media_source_id) = if item.library_id
        == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID
        && item.item_type == "MOVIE"
    {
        let playback_sources = match catalog
            .global_collection_playback_sources(principal, &item.id)
            .await
        {
            Ok(Some(sources)) => sources,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                return StatusCode::NOT_FOUND.into_response();
            }
        };
        (
            playback_sources.copies,
            playback_sources.preferred_source_item_id,
            playback_sources.preferred_media_source_id,
        )
    } else {
        (vec![item.clone()], None, None)
    };
    let mut playback_items = playback_items;
    // The first play of a local file without media information pays one synchronous ffprobe so
    // the response carries a runtime; sources that already have a probe result are untouched.
    // Only the source this request would actually play is probed.
    let probe_target = emby_ordered_playback_sources(
        &playback_items,
        preferred_source_item_id.as_deref(),
        preferred_media_source_id.as_deref(),
        query.media_source_id.as_deref(),
        request.media_source_id.as_deref(),
    )
    .and_then(|sources| {
        sources
            .first()
            .filter(|(_, source)| playback_source_missing_media_info(source))
            .map(|(source_item, source)| (source_item.id.clone(), source.id.clone()))
    });
    if let Some((item_id, source_id)) = probe_target {
        probe_playback_source(
            &state,
            catalog,
            principal,
            &mut playback_items,
            &item_id,
            &source_id,
        )
        .await;
    }
    if let Some(hexgate) = state.hexgate() {
        for playback_item in &mut playback_items {
            crate::application::hexgate_bridges::enrich_item_cloud_subtitles(
                hexgate,
                playback_item,
            )
            .await;
        }
    }
    let Some(sources) = emby_ordered_playback_sources(
        &playback_items,
        preferred_source_item_id.as_deref(),
        preferred_media_source_id.as_deref(),
        query.media_source_id.as_deref(),
        request.media_source_id.as_deref(),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(hexgate) = state.hexgate()
        && let Some((source_item, primary_source)) = sources.first()
        && primary_source.source_kind.eq_ignore_ascii_case("STRM_URL")
        && let Some(external_url) = primary_source.external_url.as_deref()
    {
        let client_ip_str = client_ip.map(|ip| ip.to_string());
        crate::application::hexgate_bridges::schedule_detail_preheat_for_strm(
            hexgate,
            &source_item.id,
            external_url,
            &user.id.to_string(),
            client_ip_str.as_deref().unwrap_or(""),
            client_user_agent(&headers).unwrap_or(""),
        );
    }
    let query_media_source_requested = query.media_source_id.is_some();
    let admission_service = state.web_playback();
    let runtime_ticks = sources.first().and_then(|(source_item, source)| {
        super::emby_catalog::emby_source_runtime_ticks(source_item, source)
    });
    let transcode_requested = method == Method::POST
        && sources.first().is_some_and(|(_, source)| {
            request.requests_server_transcoding_for_source(force_transcode, source)
        });
    if let Some((source_item, source)) = sources.first() {
        tracing::info!(
            event = "emby_playback_negotiation",
            item_id_prefix = %playback_identifier_prefix(&source_item.id),
            source_id_prefix = %playback_identifier_prefix(&source.id),
            source_kind = %source.source_kind,
            query_media_source_requested,
            body_media_source_requested = request.media_source_id.is_some(),
            enable_direct_play = ?request.enable_direct_play,
            enable_direct_stream = ?request.enable_direct_stream,
            enable_transcoding = ?request.enable_transcoding,
            allow_video_stream_copy = ?request.allow_video_stream_copy,
            allow_audio_stream_copy = ?request.allow_audio_stream_copy,
            device_profile_present = request.device_profile.is_some(),
            device_profile_hls = request
                .device_profile
                .as_ref()
                .is_some_and(EmbyDeviceProfile::supports_lux_hls),
            direct_play_compatibility = ?request
                .device_profile
                .as_ref()
                .map(|profile| profile.direct_play_compatibility(source)),
            source_bitrate = ?source.bitrate,
            max_streaming_bitrate = ?request.effective_max_streaming_bitrate(),
            source_bitrate_exceeds_limit = request.source_exceeds_streaming_bitrate(source),
            force_transcode,
            transcode_requested,
            "negotiated Emby playback source"
        );
    }
    let needs_strm_resolver = sources
        .iter()
        .any(|(_, source)| emby_source_needs_strm_resolver(source));
    let transcode_user_id = user.id.to_string();
    let transcode_source_item_id = sources
        .first()
        .map(|(source_item, _)| source_item.id.as_str());
    let transcode_container = if transcode_requested {
        let Some((_, source)) = sources.first() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        match request.selected_hls_container(source) {
            Ok(container) => Some(container),
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    } else {
        None
    };

    let (
        (),
        strm_resolver_available,
        transcoding_enabled,
        transcode_start_time_ticks,
        authorization_context,
    ) = match tokio::try_join!(
        async {
            check_web_playback_admission(&headers, admission_service, &transcode_user_id)
                .await
                .map_err(|response| *response)
        },
        async {
            if needs_strm_resolver {
                state
                    .plugins()
                    .has_available_strm_resolver()
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
            } else {
                Ok(false)
            }
        },
        async { Ok::<_, Response>(admission_service.transcoding_settings().await.enabled) },
        async {
            if transcode_requested {
                let Some(source_item_id) = transcode_source_item_id else {
                    return Err(StatusCode::NOT_FOUND.into_response());
                };
                emby_transcoding_start_time_ticks(
                    &state,
                    &transcode_user_id,
                    source_item_id,
                    request.start_time_ticks,
                    runtime_ticks,
                )
                .await
                .map_err(IntoResponse::into_response)
            } else {
                Ok(None)
            }
        },
        async {
            if transcode_requested {
                emby_playback_authorization_context(
                    &headers,
                    query.api_key.as_deref(),
                    query.client.as_deref(),
                    &state,
                    &device_id,
                )
                .await
                .map_err(IntoResponse::into_response)
            } else {
                Ok((None, None))
            }
        },
    ) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let transcode_session = if transcode_requested {
        let Some((source_item, source)) = sources.first() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        match create_emby_transcoding_session(
            &state,
            &user,
            &source_item.id,
            source,
            EmbyTranscodingSessionOptions {
                request: &request,
                authorization_device_id: authorization_context.0.as_deref(),
                authorization_client_name: authorization_context.1.as_deref(),
                hls: HlsStartOptions {
                    segment_container: transcode_container.unwrap_or(HlsSegmentContainer::MpegTs),
                    start_time_ticks: transcode_start_time_ticks,
                    runtime_ticks,
                },
            },
        )
        .await
        {
            Ok(session) => session,
            Err(status) => return status.into_response(),
        }
    } else {
        None
    };
    let play_session_id = transcode_session
        .as_ref()
        .map(|session| session.play_session_id.clone())
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    let direct_ticket_expires_at =
        current_unix_timestamp().saturating_add(EMBY_DIRECT_STREAM_TTL_SECONDS);
    let mut direct_ticket_issued = false;
    let media_sources = sources
        .into_iter()
        .map(|(source_item, source)| {
            let mut value = super::emby_catalog::emby_media_source_json_for_item(
                source_item,
                source,
                true,
                strm_resolver_available,
                true,
            );
            let source_transcode_session = transcode_session
                .as_ref()
                .filter(|session| session.media_source_id == source.id);
            let source_can_transcode = transcoding_enabled
                && source.source_kind == "LOCAL_FILE"
                && (source_transcode_session.is_some()
                    || request.enable_transcoding != Some(false)
                        && (request.enable_transcoding == Some(true)
                            || request
                                .device_profile
                                .as_ref()
                                .is_some_and(EmbyDeviceProfile::supports_lux_hls)));
            let direct_play_disabled = source_transcode_session.is_some()
                || (transcoding_enabled
                    && (request.enable_direct_play == Some(false) || force_transcode));
            if let Value::Object(object) = &mut value {
                object.insert(
                    "RunTimeTicks".to_owned(),
                    super::emby_catalog::emby_source_runtime_ticks(source_item, source)
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                if source_can_transcode {
                    // Emby advertises the device's available transcoding
                    // profiles even when direct play wins this request.
                    // Clients need this capability bit to offer a
                    // transcoding fallback on a later request.
                    object.insert("SupportsTranscoding".to_owned(), json!(true));
                }
                if direct_play_disabled {
                    // A transcoding offer must not leave direct play enabled,
                    // otherwise clients can ignore TranscodingUrl.
                    object.insert("SupportsDirectPlay".to_owned(), json!(false));
                    if source_transcode_session.is_some() {
                        object.insert("SupportsDirectStream".to_owned(), json!(false));
                    }
                }
            }
            let has_direct_stream_url = value.get("DirectStreamUrl").is_some_and(Value::is_string);
            let transcoding_url = source_transcode_session.as_ref().and_then(|session| {
                Some(state.web_playback()).and_then(|service| {
                    emby_transcoding_url(
                        service,
                        &source_item.id,
                        source,
                        session,
                        EmbyTranscodingUrlOptions {
                            request: &request,
                            hls: HlsStartOptions {
                                segment_container: transcode_container
                                    .unwrap_or(HlsSegmentContainer::MpegTs),
                                start_time_ticks: transcode_start_time_ticks,
                                runtime_ticks,
                            },
                            device_id: &device_id,
                        },
                    )
                })
            });
            if let Value::Object(object) = &mut value {
                if source_transcode_session.is_none()
                    && has_direct_stream_url
                    && let Some(url) = emby_signed_direct_stream_url(
                        state.web_playback(),
                        &source_item.id,
                        source,
                        &user,
                        &play_session_id,
                        direct_ticket_expires_at,
                        if emby_source_needs_proxy_identity(source) {
                            standard_api_key.as_deref()
                        } else {
                            None
                        },
                        &device_id,
                    )
                {
                    direct_ticket_issued = true;
                    object.insert("DirectStreamUrl".to_owned(), json!(url));
                    // External proxies use the standard Emby token to identify
                    // the proxy user, while Lux requires the signed ticket.
                    // URL/path STRM sources already carry the token for clients
                    // that ignore AddApiKeyToDirectStreamUrl.
                    object.insert(
                        "AddApiKeyToDirectStreamUrl".to_owned(),
                        json!(emby_source_needs_proxy_identity(source)),
                    );
                }
                if let Some(url) = transcoding_url {
                    let segment_container =
                        transcode_container.unwrap_or(HlsSegmentContainer::MpegTs);
                    object.insert("SupportsTranscoding".to_owned(), json!(true));
                    object.insert("TranscodingUrl".to_owned(), json!(url));
                    object.insert("TranscodingSubProtocol".to_owned(), json!("hls"));
                    object.insert(
                        "TranscodingContainer".to_owned(),
                        json!(segment_container.emby_container()),
                    );
                    object.insert(
                        "TranscodingMimeType".to_owned(),
                        json!(segment_container.mime_type()),
                    );
                    // Emby keeps DirectStreamUrl and TranscodingUrl pointed at
                    // the same HLS manifest during transcoding.
                    object.insert("DirectStreamUrl".to_owned(), json!(url.clone()));
                    object.insert("AddApiKeyToDirectStreamUrl".to_owned(), json!(false));
                }
            }
            if let Some(session) = transcode_session
                .as_ref()
                .filter(|session| session.media_source_id == source.id)
            {
                tracing::info!(
                    event = "emby_transcoding_offer",
                    item_id_prefix = %playback_identifier_prefix(&source_item.id),
                    source_id_prefix = %playback_identifier_prefix(&source.id),
                    session_id_prefix = %playback_identifier_prefix(&session.id),
                    transcoding_url_present = value
                        .get("TranscodingUrl")
                        .is_some_and(|value| value.is_string()),
                    supports_direct_play = value
                        .get("SupportsDirectPlay")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    supports_direct_stream = value
                        .get("SupportsDirectStream")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    "prepared Emby transcoding offer"
                );
            }
            value
        })
        .collect::<Vec<_>>();
    if direct_ticket_issued {
        let authorization_context = match emby_playback_authorization_context(
            &headers,
            query.api_key.as_deref(),
            query.client.as_deref(),
            &state,
            &device_id,
        )
        .await
        {
            Ok(context) => context,
            Err(status) => return status.into_response(),
        };
        let service = state.web_playback();
        let user_id = user.id.to_string();
        if service
            .register_emby_direct_playback_ticket(
                &user_id,
                &play_session_id,
                authorization_context.0.as_deref(),
                authorization_context.1.as_deref(),
                direct_ticket_expires_at,
                current_unix_timestamp(),
            )
            .await
            .is_err()
        {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    Json(json!({
        "PlaySessionId": play_session_id,
        // Emby clients use this item-level duration as the canonical media
        // duration alongside the VOD HLS manifest and playback callbacks.
        "RunTimeTicks": runtime_ticks,
        "MediaSources": media_sources,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct EmbyPlaybackInfoRequest {
    #[serde(
        rename = "MediaSourceId",
        alias = "mediaSourceId",
        alias = "media_source_id"
    )]
    pub(super) media_source_id: Option<String>,
    #[serde(
        rename = "MaxStreamingBitrate",
        alias = "maxStreamingBitrate",
        alias = "max_streaming_bitrate"
    )]
    pub(super) max_streaming_bitrate: Option<i64>,
    #[serde(rename = "EnableDirectPlay", alias = "enableDirectPlay")]
    pub(super) enable_direct_play: Option<bool>,
    #[serde(rename = "EnableDirectStream", alias = "enableDirectStream")]
    pub(super) enable_direct_stream: Option<bool>,
    #[serde(rename = "EnableTranscoding", alias = "enableTranscoding")]
    pub(super) enable_transcoding: Option<bool>,
    #[serde(rename = "AllowVideoStreamCopy", alias = "allowVideoStreamCopy")]
    pub(super) allow_video_stream_copy: Option<bool>,
    #[serde(rename = "AllowAudioStreamCopy", alias = "allowAudioStreamCopy")]
    pub(super) allow_audio_stream_copy: Option<bool>,
    #[serde(rename = "AudioStreamIndex", alias = "audioStreamIndex")]
    pub(super) audio_stream_index: Option<i64>,
    #[serde(rename = "SubtitleStreamIndex", alias = "subtitleStreamIndex")]
    pub(super) subtitle_stream_index: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_emby_optional_i64",
        rename = "MaxAudioChannels",
        alias = "maxAudioChannels"
    )]
    pub(super) max_audio_channels: Option<i64>,
    #[serde(rename = "StartTimeTicks", alias = "startTimeTicks")]
    pub(super) start_time_ticks: Option<i64>,
    #[serde(rename = "SegmentContainer", alias = "segmentContainer")]
    pub(super) segment_container: Option<String>,
    #[serde(rename = "TranscodingContainer", alias = "transcodingContainer")]
    pub(super) transcoding_container: Option<String>,
    #[serde(rename = "DeviceProfile", alias = "deviceProfile")]
    pub(super) device_profile: Option<EmbyDeviceProfile>,
    #[serde(skip)]
    pub(super) request_container_hints: Vec<String>,
}

impl EmbyPlaybackInfoRequest {
    pub(super) fn apply_query_parameters(&mut self, raw_query: &RawQuery) {
        let Some(raw_query) = raw_query.0.as_deref() else {
            return;
        };
        for (name, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if name.eq_ignore_ascii_case("MaxStreamingBitrate")
                || name.eq_ignore_ascii_case("max_streaming_bitrate")
            {
                if let Ok(value) = value.parse::<i64>() {
                    self.max_streaming_bitrate = Some(value);
                }
                continue;
            }
            if name.eq_ignore_ascii_case("StartTimeTicks")
                || name.eq_ignore_ascii_case("start_time_ticks")
            {
                if let Ok(value) = value.parse::<i64>() {
                    self.start_time_ticks = Some(value);
                }
                continue;
            }
            if name.eq_ignore_ascii_case("SegmentContainer")
                || name.eq_ignore_ascii_case("segment_container")
                || name.eq_ignore_ascii_case("TranscodingContainer")
                || name.eq_ignore_ascii_case("transcoding_container")
            {
                self.request_container_hints.push(value.into_owned());
                continue;
            }
            let value = match parse_emby_bool(value.as_ref()) {
                Some(value) => value,
                None => continue,
            };
            if name.eq_ignore_ascii_case("EnableDirectPlay")
                || name.eq_ignore_ascii_case("enable_direct_play")
            {
                self.enable_direct_play = Some(value);
            } else if name.eq_ignore_ascii_case("EnableDirectStream")
                || name.eq_ignore_ascii_case("enable_direct_stream")
            {
                self.enable_direct_stream = Some(value);
            } else if name.eq_ignore_ascii_case("EnableTranscoding")
                || name.eq_ignore_ascii_case("enable_transcoding")
            {
                self.enable_transcoding = Some(value);
            } else if name.eq_ignore_ascii_case("AllowVideoStreamCopy")
                || name.eq_ignore_ascii_case("allow_video_stream_copy")
            {
                self.allow_video_stream_copy = Some(value);
            } else if name.eq_ignore_ascii_case("AllowAudioStreamCopy")
                || name.eq_ignore_ascii_case("allow_audio_stream_copy")
            {
                self.allow_audio_stream_copy = Some(value);
            }
        }
    }

    pub(super) fn requests_server_transcoding(&self, force_transcode: bool) -> bool {
        force_transcode
            || (self.enable_transcoding == Some(true) && self.enable_direct_play != Some(true))
    }

    pub(super) fn requests_server_transcoding_for_source(
        &self,
        force_transcode: bool,
        source: &crate::application::catalog::CatalogSource,
    ) -> bool {
        // URL STRM sources are handed to the external playback proxy. Lux's
        // HLS pipeline is intentionally local-file-only, so a client profile
        // mismatch must not turn this source into an impossible transcode
        // request.
        if source.source_kind.eq_ignore_ascii_case("STRM_URL") {
            return false;
        }
        if self.device_profile.is_none() {
            return self.requests_server_transcoding(force_transcode);
        }
        if force_transcode {
            return true;
        }
        if self.enable_transcoding == Some(true) {
            if self.enable_direct_play != Some(true) {
                return true;
            }
            return self.device_profile.as_ref().is_some_and(|profile| {
                profile.supports_lux_hls()
                    && self.source_requires_server_transcoding(profile, source)
            });
        }
        if self.force_explicitly_selects_a_plan() {
            return false;
        }
        self.device_profile.as_ref().is_some_and(|profile| {
            profile.supports_lux_hls() && self.source_requires_server_transcoding(profile, source)
        })
    }

    fn source_requires_server_transcoding(
        &self,
        profile: &EmbyDeviceProfile,
        source: &crate::application::catalog::CatalogSource,
    ) -> bool {
        profile.direct_play_compatibility(source) == EmbyProfileCompatibility::Incompatible
            || self.source_exceeds_streaming_bitrate(source)
    }

    pub(super) fn effective_max_streaming_bitrate(&self) -> Option<i64> {
        self.max_streaming_bitrate.or_else(|| {
            self.device_profile
                .as_ref()
                .and_then(|profile| profile.max_streaming_bitrate)
        })
    }

    pub(super) fn source_exceeds_streaming_bitrate(
        &self,
        source: &crate::application::catalog::CatalogSource,
    ) -> bool {
        let Some(limit) = self
            .effective_max_streaming_bitrate()
            .filter(|limit| *limit > 0)
        else {
            return false;
        };
        source
            .bitrate
            .is_some_and(|bitrate| bitrate > 0 && bitrate > limit)
    }

    fn force_explicitly_selects_a_plan(&self) -> bool {
        self.enable_direct_play.is_some() || self.enable_transcoding.is_some()
    }

    pub(super) fn playback_capabilities_for_source(
        &self,
        source: Option<&crate::application::catalog::CatalogSource>,
    ) -> PlaybackCapabilities {
        // Emby treats omitted playback switches as enabled for POST
        // PlaybackInfo requests. This matters for clients that send only a
        // DeviceProfile in the body.
        let direct_stream = self.enable_direct_stream.unwrap_or(true);
        let allow_video_stream_copy = self.allow_video_stream_copy.unwrap_or(true);
        let allow_audio_stream_copy = self.allow_audio_stream_copy.unwrap_or(true);
        let (video_copy_allowed, audio_copy_allowed) = self
            .device_profile
            .as_ref()
            .zip(source)
            .map(|(profile, source)| {
                (
                    profile.supports_hls_video_copy(source),
                    profile.supports_hls_audio_copy(source),
                )
            })
            .unwrap_or((true, true));
        let video_bitrate_exceeds_limit =
            source.is_some_and(|source| self.source_exceeds_streaming_bitrate(source));
        PlaybackCapabilities {
            direct_play: false,
            hls: true,
            video_copy_to_fmp4: direct_stream
                && allow_video_stream_copy
                && video_copy_allowed
                && !video_bitrate_exceeds_limit,
            audio_copy_to_fmp4: direct_stream && allow_audio_stream_copy && audio_copy_allowed,
            hardware_transcode: true,
            software_transcode: true,
        }
    }

    pub(super) fn selected_hls_container(
        &self,
        _source: &crate::application::catalog::CatalogSource,
    ) -> Result<HlsSegmentContainer, EmbyHlsContainerError> {
        let requested = self.requested_hls_container()?;
        let Some(device_profile) = self.device_profile.as_ref() else {
            return Ok(requested.unwrap_or(HlsSegmentContainer::MpegTs));
        };
        let profiles = device_profile
            .transcoding_profiles
            .iter()
            .filter(|profile| {
                is_video_profile(profile.profile_type.as_deref())
                    && is_hls_profile(profile)
                    && profile.supports_hls_segment_container()
            })
            .collect::<Vec<_>>();
        if let Some(requested) = requested {
            if profiles
                .iter()
                .any(|profile| profile.supports_hls_segment_container_value(requested))
            {
                return Ok(requested);
            }
            if profiles.is_empty() {
                return Ok(requested);
            }
            return Err(EmbyHlsContainerError::Unsupported);
        }
        Ok(profiles
            .first()
            .and_then(|profile| profile.first_hls_segment_container())
            .unwrap_or(HlsSegmentContainer::MpegTs))
    }

    fn requested_hls_container(
        &self,
    ) -> Result<Option<HlsSegmentContainer>, EmbyHlsContainerError> {
        let mut values = self
            .segment_container
            .iter()
            .chain(self.transcoding_container.iter())
            .chain(self.request_container_hints.iter());
        let mut selected = None;
        for value in values.by_ref() {
            let container =
                normalize_hls_segment_container(value).ok_or(EmbyHlsContainerError::Invalid)?;
            if selected.is_some_and(|existing| existing != container) {
                return Err(EmbyHlsContainerError::Conflict);
            }
            selected = Some(container);
        }
        Ok(selected)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EmbyHlsContainerError {
    Invalid,
    Conflict,
    Unsupported,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct EmbyDeviceProfile {
    #[serde(
        rename = "MaxStreamingBitrate",
        alias = "maxStreamingBitrate",
        alias = "max_streaming_bitrate"
    )]
    pub(super) max_streaming_bitrate: Option<i64>,
    #[serde(default, rename = "DirectPlayProfiles", alias = "directPlayProfiles")]
    pub(super) direct_play_profiles: Vec<EmbyPlaybackProfile>,
    #[serde(default, rename = "TranscodingProfiles", alias = "transcodingProfiles")]
    pub(super) transcoding_profiles: Vec<EmbyPlaybackProfile>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct EmbyPlaybackProfile {
    #[serde(rename = "Container", alias = "container")]
    pub(super) container: Option<String>,
    #[serde(rename = "VideoCodec", alias = "videoCodec")]
    pub(super) video_codec: Option<String>,
    #[serde(rename = "AudioCodec", alias = "audioCodec")]
    pub(super) audio_codec: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_emby_optional_i64",
        rename = "MaxAudioChannels",
        alias = "maxAudioChannels"
    )]
    pub(super) max_audio_channels: Option<i64>,
    #[serde(rename = "Protocol", alias = "protocol")]
    pub(super) protocol: Option<String>,
    #[serde(rename = "Type", alias = "type")]
    pub(super) profile_type: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EmbyProfileCompatibility {
    Compatible,
    Incompatible,
    Unknown,
}

impl EmbyDeviceProfile {
    fn supports_lux_hls(&self) -> bool {
        self.transcoding_profiles.iter().any(|profile| {
            is_video_profile(profile.profile_type.as_deref())
                && is_hls_profile(profile)
                && profile.supports_hls_segment_container()
        })
    }

    pub(super) fn direct_play_compatibility(
        &self,
        source: &crate::application::catalog::CatalogSource,
    ) -> EmbyProfileCompatibility {
        let video_codec = source
            .streams
            .iter()
            .find(|stream| stream.stream_type.eq_ignore_ascii_case("VIDEO"))
            .and_then(|stream| stream.codec.as_deref());
        let audio_codec = source
            .streams
            .iter()
            .find(|stream| stream.stream_type.eq_ignore_ascii_case("AUDIO"))
            .and_then(|stream| stream.codec.as_deref());
        let mut has_unknown_profile = false;
        for profile in &self.direct_play_profiles {
            if !is_video_profile(profile.profile_type.as_deref()) {
                continue;
            }
            match profile.direct_play_compatibility(
                source.container.as_deref(),
                video_codec,
                audio_codec,
            ) {
                EmbyProfileCompatibility::Compatible => {
                    return EmbyProfileCompatibility::Compatible;
                }
                EmbyProfileCompatibility::Unknown => has_unknown_profile = true,
                EmbyProfileCompatibility::Incompatible => {}
            }
        }
        if has_unknown_profile {
            EmbyProfileCompatibility::Unknown
        } else {
            EmbyProfileCompatibility::Incompatible
        }
    }

    fn supports_hls_video_copy(&self, source: &crate::application::catalog::CatalogSource) -> bool {
        let video_codec = source
            .streams
            .iter()
            .find(|stream| stream.stream_type.eq_ignore_ascii_case("VIDEO"))
            .and_then(|stream| stream.codec.as_deref());
        self.transcoding_profiles.iter().any(|profile| {
            is_video_profile(profile.profile_type.as_deref())
                && is_hls_profile(profile)
                && codec_value_compatibility(profile.video_codec.as_deref(), video_codec)
                    == EmbyProfileCompatibility::Compatible
        })
    }

    fn supports_hls_audio_copy(&self, source: &crate::application::catalog::CatalogSource) -> bool {
        let audio_codec = source
            .streams
            .iter()
            .find(|stream| stream.stream_type.eq_ignore_ascii_case("AUDIO"))
            .and_then(|stream| stream.codec.as_deref());
        self.transcoding_profiles.iter().any(|profile| {
            is_video_profile(profile.profile_type.as_deref())
                && is_hls_profile(profile)
                && codec_value_compatibility(profile.audio_codec.as_deref(), audio_codec)
                    == EmbyProfileCompatibility::Compatible
        })
    }
}

impl EmbyPlaybackProfile {
    fn supports_hls_segment_container(&self) -> bool {
        self.container.as_deref().is_none_or(|value| {
            value
                .split(',')
                .any(|value| normalize_hls_segment_container(value).is_some())
        })
    }

    fn supports_hls_segment_container_value(&self, container: HlsSegmentContainer) -> bool {
        self.container.as_deref().is_none_or(|value| {
            value
                .split(',')
                .any(|value| normalize_hls_segment_container(value) == Some(container))
        })
    }

    fn first_hls_segment_container(&self) -> Option<HlsSegmentContainer> {
        self.container
            .as_deref()
            .and_then(|value| value.split(',').find_map(normalize_hls_segment_container))
    }

    pub(super) fn direct_play_compatibility(
        &self,
        container: Option<&str>,
        video_codec: Option<&str>,
        audio_codec: Option<&str>,
    ) -> EmbyProfileCompatibility {
        let constraints = [
            profile_value_compatibility(
                self.container.as_deref(),
                container,
                emby_container_values_match,
            ),
            codec_value_compatibility(self.video_codec.as_deref(), video_codec),
            codec_value_compatibility(self.audio_codec.as_deref(), audio_codec),
        ];
        if constraints.contains(&EmbyProfileCompatibility::Incompatible) {
            EmbyProfileCompatibility::Incompatible
        } else if constraints.contains(&EmbyProfileCompatibility::Unknown) {
            EmbyProfileCompatibility::Unknown
        } else {
            EmbyProfileCompatibility::Compatible
        }
    }
}

pub(super) fn normalize_hls_segment_container(value: &str) -> Option<HlsSegmentContainer> {
    match value.trim().to_ascii_lowercase().as_str() {
        "ts" | "mpegts" | "m2ts" => Some(HlsSegmentContainer::MpegTs),
        "mp4" | "fmp4" => Some(HlsSegmentContainer::FragmentedMp4),
        _ => None,
    }
}

pub(super) fn is_hls_profile(profile: &EmbyPlaybackProfile) -> bool {
    profile
        .protocol
        .as_deref()
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("hls"))
}

pub(super) fn is_video_profile(profile_type: Option<&str>) -> bool {
    profile_type.is_none_or(|value| {
        let value = value.trim();
        value.is_empty() || value.eq_ignore_ascii_case("video")
    })
}

fn profile_value_compatibility(
    profile_value: Option<&str>,
    actual_value: Option<&str>,
    values_match: impl Fn(&str, &str) -> bool,
) -> EmbyProfileCompatibility {
    let Some(profile_value) = profile_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return EmbyProfileCompatibility::Compatible;
    };
    let Some(actual_value) = actual_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return EmbyProfileCompatibility::Unknown;
    };
    if profile_value
        .split(',')
        .any(|candidate| values_match(candidate.trim(), actual_value))
    {
        EmbyProfileCompatibility::Compatible
    } else {
        EmbyProfileCompatibility::Incompatible
    }
}

fn codec_value_compatibility(
    profile_value: Option<&str>,
    actual_value: Option<&str>,
) -> EmbyProfileCompatibility {
    profile_value_compatibility(profile_value, actual_value, |candidate, actual| {
        normalize_emby_codec(candidate) == normalize_emby_codec(actual)
    })
}

fn values_match(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn emby_container_values_match(left: &str, right: &str) -> bool {
    let left_is_matroska = ["mkv", "matroska", "matroska,webm"]
        .iter()
        .any(|value| left.trim().eq_ignore_ascii_case(value));
    let right_is_matroska = ["mkv", "matroska", "matroska,webm"]
        .iter()
        .any(|value| right.trim().eq_ignore_ascii_case(value));
    (left_is_matroska && right_is_matroska) || values_match(left.trim(), right.trim())
}

fn normalize_emby_codec(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "avc" => "h264".to_owned(),
        "h265" => "hevc".to_owned(),
        "mp4a" => "aac".to_owned(),
        value => value.to_owned(),
    }
}

/// A local source is missing media information while its probe status is still `PENDING`: the
/// scan created the source but no probe result has been stored yet. STRM sources keep their
/// plugin-driven background probe and are never probed from a request.
pub(super) fn playback_source_missing_media_info(
    source: &crate::application::catalog::CatalogSource,
) -> bool {
    source.source_kind == "LOCAL_FILE" && source.probe_status == "PENDING"
}

/// Builds the request's media source list in the order the client will see it: the preferred
/// copy and source first, then the default version. `None` means "not found" (empty list or an
/// explicitly requested source id that is absent).
fn emby_ordered_playback_sources<'a>(
    playback_items: &'a [CatalogItem],
    preferred_source_item_id: Option<&str>,
    preferred_media_source_id: Option<&str>,
    query_media_source_id: Option<&str>,
    body_media_source_id: Option<&str>,
) -> Option<Vec<(&'a CatalogItem, &'a CatalogSource)>> {
    let mut sources = playback_items
        .iter()
        .flat_map(|source_item| {
            source_item
                .media_sources
                .iter()
                .map(move |source| (source_item, source))
        })
        .collect::<Vec<_>>();
    if sources.is_empty() {
        return None;
    }
    // Keep each version attached to its original item so the DTO, media URL, subtitle routes
    // and HLS session all authorize against the real owner.
    sources.sort_by_key(|(source_item, source)| {
        let preferred_copy = usize::from(preferred_source_item_id != Some(source_item.id.as_str()));
        let preferred_source = usize::from(preferred_media_source_id != Some(source.id.as_str()));
        let default_version =
            usize::from(!crate::application::catalog::belongs_to_default_version(
                &source_item.media_sources,
                source,
            ));
        (preferred_copy, preferred_source, default_version)
    });
    for requested in [query_media_source_id, body_media_source_id]
        .into_iter()
        .flatten()
    {
        let index = sources
            .iter()
            .position(|(_, source)| source.id == requested)?;
        let source = sources.remove(index);
        sources.insert(0, source);
    }
    Some(sources)
}

/// Probes the source this request would play when it still lacks media information, then reloads
/// its item so the response carries the freshly stored runtime and streams.
///
/// A failed or skipped probe leaves the source as it was and never fails the request: the client
/// still gets a playable source, just without a runtime.
async fn probe_playback_source(
    state: &ReadyAppState,
    catalog: &crate::application::catalog::CatalogService,
    principal: AccessPrincipal,
    playback_items: &mut [CatalogItem],
    item_id: &str,
    source_id: &str,
) {
    match state
        .probe()
        .probe_source_for_playback(item_id, source_id)
        .await
    {
        Ok(PlaybackProbeOutcome::Probed) => {}
        Ok(PlaybackProbeOutcome::Failed) => {
            tracing::warn!(
                event = "emby_playback_probe_failed",
                item_id_prefix = %playback_identifier_prefix(item_id),
                source_id_prefix = %playback_identifier_prefix(source_id),
                "first-play media probe failed; using stored media information"
            );
            return;
        }
        Ok(PlaybackProbeOutcome::NotNeeded | PlaybackProbeOutcome::Skipped) => return,
        Err(error) => {
            tracing::warn!(
                event = "emby_playback_probe_error",
                item_id_prefix = %playback_identifier_prefix(item_id),
                source_id_prefix = %playback_identifier_prefix(source_id),
                %error,
                "first-play media probe could not run; using stored media information"
            );
            return;
        }
    }
    // Re-read through the same access path that produced the item, so a concurrent deletion or
    // permission change keeps the response consistent with the caller's principal.
    if let Some(item) = playback_items.iter_mut().find(|item| item.id == item_id)
        && let Ok(Some(fresh)) = catalog.find_item(principal, &item.id).await
    {
        *item = fresh;
    }
}

pub(super) fn parse_emby_playback_info_request(
    body: &Bytes,
) -> Result<EmbyPlaybackInfoRequest, StatusCode> {
    if body.is_empty() || body.iter().all(u8::is_ascii_whitespace) {
        return Ok(EmbyPlaybackInfoRequest::default());
    }
    let mut request: EmbyPlaybackInfoRequest =
        serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    // Clients echo the id PlaybackInfo returned; STRM sources hand out a 32 hex public id, so the
    // stored identifier has to be restored before any source lookup.
    request.media_source_id = request
        .media_source_id
        .as_deref()
        .map(emby_internal_source_id);
    Ok(request)
}

pub(super) fn deserialize_emby_optional_media_source_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.as_deref().map(emby_internal_source_id))
}

fn deserialize_emby_optional_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(serde_json::Value::Number(value)) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected a signed integer")),
        Some(serde_json::Value::String(value)) => value
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| serde::de::Error::custom("expected an integer or integer string")),
        Some(_) => Err(serde::de::Error::custom(
            "expected an integer or integer string",
        )),
    }
}

fn parse_emby_bool(value: &str) -> Option<bool> {
    match value.trim() {
        "1" => Some(true),
        "0" => Some(false),
        value if value.eq_ignore_ascii_case("true") => Some(true),
        value if value.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

pub(super) fn emby_force_transcode_from_raw(raw_query: &RawQuery) -> bool {
    raw_query.0.as_deref().is_some_and(|raw_query| {
        url::form_urlencoded::parse(raw_query.as_bytes()).any(|(name, value)| {
            name.eq_ignore_ascii_case("forceTranscode")
                && parse_emby_bool(value.as_ref()) == Some(true)
        })
    })
}

struct EmbyTranscodingSessionOptions<'a> {
    request: &'a EmbyPlaybackInfoRequest,
    authorization_device_id: Option<&'a str>,
    authorization_client_name: Option<&'a str>,
    hls: HlsStartOptions,
}

async fn create_emby_transcoding_session(
    state: &ReadyAppState,
    user: &UserRecord,
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    options: EmbyTranscodingSessionOptions<'_>,
) -> Result<Option<CreatedWebPlaybackSession>, StatusCode> {
    if source.source_kind != "LOCAL_FILE" {
        return Ok(None);
    }
    let service = state.web_playback();
    if !service.transcoding_settings().await.enabled {
        return Ok(None);
    }
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let stored_source = match access
        .authorized_playback_source(principal, item_id, Some(&source.id))
        .await
    {
        Ok(Some(source)) => source,
        Ok(None) => return Err(StatusCode::NOT_FOUND),
        Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    };
    let user_id = user.id.to_string();
    let input =
        match canonical_local_media_path(&stored_source.root_path, &stored_source.relative_path)
            .await
        {
            Ok(path) => path,
            Err(LocalPathError::Missing) => return Err(StatusCode::NOT_FOUND),
            Err(LocalPathError::Forbidden) => return Err(StatusCode::FORBIDDEN),
        };
    let video_bitrate = emby_transcoding_video_bitrate(source, options.request);
    let created = service
        .create_and_start_emby_hls(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: user.is_admin,
                item_id,
                media_source_id: &source.id,
                play_session_prefix: "lux-emby",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: options
                    .request
                    .playback_capabilities_for_source(Some(source)),
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            &input,
            video_bitrate,
            options.hls,
        )
        .await
        .map_err(emby_playback_session_error_status)?;
    if !matches!(created.plan, WebPlaybackPlan::ServerHls { .. }) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if let Err(error) = service
        .set_authorization_context(
            &created.id,
            &user_id,
            options.authorization_device_id,
            options.authorization_client_name,
        )
        .await
    {
        let _ = service
            .fail(&created.id, &user_id, "AUTHORIZATION_FAILED")
            .await;
        return Err(emby_playback_session_error_status(error));
    }
    if let WebPlaybackPlan::ServerHls { tier } = &created.plan {
        let output = emby_transcoding_output(
            source,
            options.request,
            *tier,
            options.hls.segment_container,
        );
        if service
            .set_transcoding_details(&created.id, &user_id, &output)
            .await
            .is_err()
        {
            let _ = service
                .fail(&created.id, &user_id, "SESSION_UPDATE_FAILED")
                .await;
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    }
    Ok(Some(created))
}

async fn emby_playback_authorization_context(
    headers: &HeaderMap,
    query_api_key: Option<&str>,
    query_client: Option<&str>,
    state: &ReadyAppState,
    request_device_id: &str,
) -> Result<(Option<String>, Option<String>), StatusCode> {
    let registered_device = if let Some(token) =
        emby_token_from_headers(headers).or_else(|| query_api_key.map(str::to_owned))
    {
        let auth = state.emby_auth();
        auth.device_info(&token)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    } else {
        None
    };
    let declared_device = emby_device_info_from_headers(headers);
    let device_id = registered_device
        .as_ref()
        .map(|device| device.device_id.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_device_id(request_device_id))
        .or_else(|| non_empty_device_id(&declared_device.device_id));
    let client_name = registered_device
        .as_ref()
        .map(|device| device.client.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_profile_value(Some(&declared_device.client)).map(str::to_owned))
        .or_else(|| {
            query_client
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        });
    Ok((device_id, client_name))
}

async fn emby_transcoding_start_time_ticks(
    state: &ReadyAppState,
    user_id: &str,
    item_id: &str,
    requested_start_time_ticks: Option<i64>,
    runtime_ticks: Option<i64>,
) -> Result<Option<i64>, StatusCode> {
    // An explicit valid client value, including zero, is authoritative. Some
    // clients omit StartTimeTicks even when they are resuming an item, so
    // recover the saved Emby/Lux position only when the field is absent.
    if let Some(start_time_ticks) = requested_start_time_ticks {
        return Ok(emby_start_time_hint(start_time_ticks, runtime_ticks));
    }
    let database = state.database();
    let user_state = database
        .find_user_item_state(user_id, item_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(user_state) = user_state else {
        return Ok(None);
    };
    if user_state.is_played {
        return Ok(None);
    }
    Ok(emby_start_time_hint(
        user_state.position_ticks,
        runtime_ticks,
    ))
}

pub(super) fn emby_start_time_hint(
    start_time_ticks: i64,
    runtime_ticks: Option<i64>,
) -> Option<i64> {
    (start_time_ticks > 0
        && !runtime_ticks.is_some_and(|runtime| runtime > 0 && start_time_ticks >= runtime))
    .then_some(start_time_ticks)
}

pub(super) fn emby_playback_session_error_status(error: WebPlaybackSessionError) -> StatusCode {
    match error {
        WebPlaybackSessionError::Invalid(_) => StatusCode::BAD_REQUEST,
        WebPlaybackSessionError::PlaybackPolicyDenied => StatusCode::FORBIDDEN,
        WebPlaybackSessionError::NotFound => StatusCode::NOT_FOUND,
        WebPlaybackSessionError::Expired | WebPlaybackSessionError::NotActive => StatusCode::GONE,
        WebPlaybackSessionError::AccessRulesUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        WebPlaybackSessionError::Hls(_) => StatusCode::BAD_GATEWAY,
        WebPlaybackSessionError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn standard_emby_playback_api_key(
    headers: &HeaderMap,
    query_api_key: Option<&str>,
    state: &ReadyAppState,
) -> Option<String> {
    // A normalized Emby credential is authoritative even when an unused Lux
    // key header is present. Without normalization, preserve the legacy guard.
    let token = if headers.contains_key("X-Lux-Api-Key")
        && !headers.contains_key(super::emby::NORMALIZED_CREDENTIAL_HEADER)
    {
        None
    } else {
        emby_token_from_headers(headers).or_else(|| {
            query_api_key
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    }?;

    // The shared management key is also accepted on Emby-compatible routes
    // for administration. Never copy it into a playback URL, even when it
    // was supplied as the query api_key.
    {
        let service = state.admin_api_key();
        match service.resolve_principal(&token).await {
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {}
        }
    }
    Some(token)
}
