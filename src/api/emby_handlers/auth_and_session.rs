use super::*;

pub(in super::super) async fn emby_authenticate(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_authenticate_request(&headers, &body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let auth = state.emby_auth().clone();
    // Resolve the account with the same rule the password check uses (normalized username, then
    // one exact display-name match) so the username, its display name and this account's id route
    // all share one failure budget. Unresolvable names keep a normalized name bucket, and a
    // storage fault is answered with 503 before any reservation is taken.
    let (login_target_result, client_ip_result) = tokio::join!(
        auth.login_target_user_id(&request.username),
        super::request_access_ip(&headers, &state),
    );
    let (resolved_user_id, login_identity) = match login_target_result {
        Ok(Some(user_id)) => {
            let identity = login_attempt_identity_for_user(&user_id);
            (Some(user_id), identity)
        }
        Ok(None) => (
            None,
            login_attempt_identity_for_unknown_name(&request.username),
        ),
        Err(crate::auth::emby::EmbyAuthError::UserStore(
            crate::auth::users::UserStoreError::InvalidUsername,
        )) => (
            None,
            login_attempt_identity_for_unknown_name(&request.username),
        ),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let login_key = login_attempt_key(&headers, &login_identity);
    if !state.login_rate_limiter.try_acquire(&login_key).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let client_ip = match client_ip_result {
        Ok(client_ip) => client_ip,
        Err(_) => {
            // No password was compared, so this attempt must not consume the window budget.
            state.login_rate_limiter.release_attempt(&login_key).await;
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let device = emby_device_info_from_headers(&headers);
    let device_type = lux_platform_from_request(&headers, Some(&device.client));
    match auth
        .authenticate_with_ip_and_device_type(
            &request.username,
            &request.password,
            &device,
            client_ip,
            device_type.as_deref(),
        )
        .await
    {
        Ok(Some(result)) => {
            emby_authentication_success_response(
                &headers, &state, &auth, &login_key, client_ip, result,
            )
            .await
        }
        Err(crate::auth::emby::EmbyAuthError::AccessDenied) => {
            // The password matched; a device, client or IP rule refused the session. Release the
            // reservation and emit no failed-credential event: a blacklisted client retrying must
            // not exhaust the account's password budget or raise brute-force alerts.
            state.login_rate_limiter.release_attempt(&login_key).await;
            StatusCode::UNAUTHORIZED.into_response()
        }
        Ok(None) => {
            if let Ok(true) = state
                .emby_migration()
                .authenticate_pending_user(&request.username, &request.password)
                .await
            {
                match auth
                    .authenticate_with_ip_and_device_type(
                        &request.username,
                        &request.password,
                        &device,
                        client_ip,
                        device_type.as_deref(),
                    )
                    .await
                {
                    Ok(Some(result)) => {
                        return emby_authentication_success_response(
                            &headers, &state, &auth, &login_key, client_ip, result,
                        )
                        .await;
                    }
                    Err(crate::auth::emby::EmbyAuthError::AccessDenied) => {
                        state.login_rate_limiter.release_attempt(&login_key).await;
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => {
                        state.login_rate_limiter.release_attempt(&login_key).await;
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Err(_) => {
                        state.login_rate_limiter.release_attempt(&login_key).await;
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    Ok(None) => {}
                }
            }
            // The reservation taken by `try_acquire` already counts this credential failure.
            // §18.3: every failed credential check emits the parseable event, including an
            // unknown username - guessing usernames is exactly what the ban list is for. Reuse
            // the resolver result this handler already holds instead of resolving it again.
            let failed_login_remote_ip = client_ip.map(|ip| ip.to_string());
            log_authentication_failure(failed_login_remote_ip.as_deref());
            if let Some(user_id) = resolved_user_id {
                record_failed_authentication_event(
                    Some(state.database()),
                    &state.admin_events,
                    &user_id,
                    "LUX_EMBY",
                    failed_login_remote_ip,
                )
                .await;
            }
            StatusCode::UNAUTHORIZED.into_response()
        }
        Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => {
            // Rule evaluation itself failed; the password may already have matched, so this is
            // not a failed credential either.
            state.login_rate_limiter.release_attempt(&login_key).await;
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(_) => {
            // A storage or rule-evaluation fault is not a failed password: release the
            // reservation so a broken backend cannot lock the account out.
            state.login_rate_limiter.release_attempt(&login_key).await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(in super::super) async fn emby_authenticate_user_id(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_authenticate_user_request(&headers, &body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let auth = state.emby_auth().clone();
    // This route authenticates the same account as `/Users/AuthenticateByName`, so it must key the
    // attempt on the resolved account as well; only ids that match no row keep their own bucket.
    let (user_result, client_ip_result) = tokio::join!(
        auth.user_by_id(&user_id),
        super::request_access_ip(&headers, &state),
    );
    let (resolved_user_id, login_identity) = match user_result {
        Ok(Some(user)) => {
            let resolved_id = user.id.to_string();
            let identity = login_attempt_identity_for_user(&resolved_id);
            (Some(resolved_id), identity)
        }
        Ok(None) => (None, login_attempt_identity_for_unknown_id(&user_id)),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let login_key = login_attempt_key(&headers, &login_identity);
    if !state.login_rate_limiter.try_acquire(&login_key).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let client_ip = match client_ip_result {
        Ok(client_ip) => client_ip,
        Err(_) => {
            state.login_rate_limiter.release_attempt(&login_key).await;
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let device = emby_device_info_from_headers(&headers);
    let device_type = lux_platform_from_request(&headers, Some(&device.client));
    match auth
        .authenticate_user_id_with_ip_and_device_type(
            &user_id,
            &request.password,
            &device,
            client_ip,
            device_type.as_deref(),
        )
        .await
    {
        Ok(Some(result)) => {
            emby_authentication_success_response(
                &headers, &state, &auth, &login_key, client_ip, result,
            )
            .await
        }
        Err(crate::auth::emby::EmbyAuthError::AccessDenied) => {
            // The password matched; a device, client or IP rule refused the session. Release the
            // reservation and emit no failed-credential event: a blacklisted client retrying must
            // not exhaust the account's password budget or raise brute-force alerts.
            state.login_rate_limiter.release_attempt(&login_key).await;
            StatusCode::UNAUTHORIZED.into_response()
        }
        Ok(None) => {
            // The reservation taken by `try_acquire` already counts this credential failure.
            // Same as above: log the attempt even when the id matches no account, once.
            let failed_login_remote_ip = client_ip.map(|ip| ip.to_string());
            log_authentication_failure(failed_login_remote_ip.as_deref());
            if let Some(resolved_user_id) = resolved_user_id {
                record_failed_authentication_event(
                    Some(state.database()),
                    &state.admin_events,
                    &resolved_user_id,
                    "LUX_EMBY",
                    failed_login_remote_ip,
                )
                .await;
            }
            StatusCode::UNAUTHORIZED.into_response()
        }
        Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => {
            state.login_rate_limiter.release_attempt(&login_key).await;
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(_) => {
            // Storage or rule-evaluation fault: release, never count it as a bad password.
            state.login_rate_limiter.release_attempt(&login_key).await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(super) async fn emby_authentication_success_response(
    headers: &HeaderMap,
    state: &ReadyAppState,
    auth: &EmbyAuthService,
    login_key: &str,
    client_ip: Option<std::net::IpAddr>,
    result: crate::auth::emby::EmbyAuthResult,
) -> Response {
    // The password was verified, so the caller's window is cleared before the remote-access
    // decision (the Web handler does the same): a rule or policy refusal is not a bad password
    // and must not leave the reservation counted.
    state.login_rate_limiter.record_success(login_key).await;
    // The login attempt was already judged with this resolved address; the policy decision reuses
    // it instead of resolving a second, possibly different, client IP.
    if state.remote_access.is_remote_address(client_ip) && !result.user.can_remote_access {
        let _ = auth.logout(&result.token).await;
        return StatusCode::FORBIDDEN.into_response();
    }
    let detected_platform = lux_platform_from_request(headers, Some(&result.device.client));
    let user_id = result.user.id.to_string();
    let remote_ip = client_ip.map(|ip| ip.to_string());
    let database = state.database();
    let (_, _, user_json) = tokio::join!(
        async {
            if let Some(device_id) = bounded_emby_device_field(&result.device.device_id) {
                let device_name = bounded_emby_device_field(&result.device.device);
                let client_name = bounded_emby_device_field(&result.device.client);
                let client_version = bounded_emby_device_field(&result.device.version);
                let seen_at = super::playback::current_unix_timestamp();
                if let Err(error) = database
                    .upsert_user_device(NewUserDeviceObservation {
                        user_id: &user_id,
                        device_id: &device_id,
                        device_name: device_name.as_deref(),
                        device_type: detected_platform.as_deref().or(Some("EMBY")),
                        client_name: client_name.as_deref().unwrap_or("Unknown"),
                        client_version: client_version.as_deref(),
                        last_remote_ip: remote_ip.as_deref(),
                        seen_at,
                    })
                    .await
                {
                    tracing::warn!(%error, "failed to update Emby user device inventory");
                }
            }
        },
        record_activity_event(
            Some(database),
            &state.admin_events,
            &user_id,
            "AUTH_LOGIN",
            None,
            json!({
                "client": result.device.client,
                "clientVersion": result.device.version,
                "deviceName": result.device.device,
                "deviceType": detected_platform.as_deref().unwrap_or(&result.device.device),
                "remoteIp": remote_ip,
            }),
        ),
        emby_user_response_json(state, &result.user),
    );
    Json(json!({
        "User": user_json,
        "SessionInfo": emby_login_session_json(&result, &state.server_id),
        "AccessToken": result.token,
        "ServerId": state.server_id
    }))
    .into_response()
}

pub(super) fn lux_platform_from_request(
    headers: &HeaderMap,
    client_name: Option<&str>,
) -> Option<String> {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::auth::emby::parse_lux_player_user_agent)
        .map(|ua| ua.platform)
        .or_else(|| client_name.and_then(crate::auth::emby::lux_platform_from_client_name))
}

pub(in super::super) fn bounded_emby_device_field(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control))
        .then(|| value.to_owned())
}

pub(super) fn parse_emby_authenticate_user_request(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<EmbyAuthenticateUserRequest, StatusCode> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or_default();
    if content_type != "application/json" {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)
}

pub(in super::super) fn parse_emby_authenticate_request(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<EmbyAuthenticateRequest, StatusCode> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or_default();

    match content_type {
        "application/json" => serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST),
        "application/x-www-form-urlencoded" => {
            let mut username = None;
            let mut password = None;
            for (key, value) in url::form_urlencoded::parse(body) {
                match key.as_ref() {
                    "Username" => username = Some(value.into_owned()),
                    "Pw" => password = Some(value.into_owned()),
                    _ => {}
                }
            }
            Ok(EmbyAuthenticateRequest {
                username: username.ok_or(StatusCode::BAD_REQUEST)?,
                password: password.ok_or(StatusCode::BAD_REQUEST)?,
            })
        }
        _ => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyTokenQuery {
    #[serde(
        rename = "api_key",
        alias = "apiKey",
        alias = "ApiKey",
        alias = "X-Emby-Token",
        alias = "x-emby-token",
        alias = "X-MediaBrowser-Token",
        alias = "x-media-browser-token"
    )]
    pub(in super::super) api_key: Option<String>,
    #[serde(rename = "tag", alias = "Tag")]
    pub(in super::super) tag: Option<String>,
    #[serde(rename = "Fields", alias = "fields", default)]
    pub(in super::super) fields: Option<String>,
    #[serde(
        rename = "ActiveWithinSeconds",
        alias = "activeWithinSeconds",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) active_within_seconds: Option<i64>,
}

/// Display-size hints, quality and overlay switches Emby clients append to image URLs.
///
/// The keys are matched case-insensitively from the raw query string because third-party
/// clients disagree on the casing of `maxWidth` / `MaxWidth` and serde aliases cannot cover
/// every spelling. Unparsable and zero hints count as absent. The cached variants are always
/// opaque JPEG without overlays, so a non-JPEG `format` or any overlay parameter keeps the
/// original image. `quality` is parsed for the diagnostic log only and never picks a tier.
#[derive(Debug, Default)]
pub(in super::super) struct EmbyImageDisplayQuery {
    pub(super) max_width: Option<u32>,
    pub(super) max_height: Option<u32>,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
    pub(super) quality: Option<u32>,
    pub(super) format: Option<String>,
    pub(super) overlay: bool,
}

/// Overlay parameters that make the answer a composited image the variant cache cannot hold.
pub(super) const EMBY_IMAGE_OVERLAY_PARAMETERS: [&str; 4] = [
    "blur",
    "percentPlayed",
    "unplayedCount",
    "addPlayedIndicator",
];

impl EmbyImageDisplayQuery {
    pub(in super::super) fn parse(raw_query: Option<&str>) -> Self {
        let mut query = Self::default();
        let Some(raw_query) = raw_query else {
            return query;
        };
        for (key, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if key.eq_ignore_ascii_case("maxWidth") {
                query.max_width = query.max_width.or(parse_emby_pixel_hint(&value));
            } else if key.eq_ignore_ascii_case("maxHeight") {
                query.max_height = query.max_height.or(parse_emby_pixel_hint(&value));
            } else if key.eq_ignore_ascii_case("width") {
                query.width = query.width.or(parse_emby_pixel_hint(&value));
            } else if key.eq_ignore_ascii_case("height") {
                query.height = query.height.or(parse_emby_pixel_hint(&value));
            } else if key.eq_ignore_ascii_case("quality") {
                query.quality = query.quality.or_else(|| value.trim().parse::<u32>().ok());
            } else if key.eq_ignore_ascii_case("format") {
                if query.format.is_none() {
                    query.format =
                        Some(value.trim().to_owned()).filter(|format| !format.is_empty());
                }
            } else if EMBY_IMAGE_OVERLAY_PARAMETERS
                .iter()
                .any(|parameter| key.eq_ignore_ascii_case(parameter))
            {
                query.overlay = true;
            }
        }
        query
    }

    /// Variant this image request may be served from, or [`ImageVariantRequest::Original`] when
    /// the response has to keep the stored bytes.
    pub(in super::super) fn variant_request(&self) -> ImageVariantRequest {
        if self.overlay || !self.is_jpeg_format() {
            return ImageVariantRequest::Original;
        }
        let width = self.max_width.or(self.width);
        let height = self.max_height.or(self.height);
        if width.is_none() && height.is_none() {
            return ImageVariantRequest::Original;
        }
        ImageVariantRequest::DisplaySize { width, height }
    }

    /// Serving intent for this request: the display box plus the format and overlay objections, so
    /// the server and the diagnostic log agree on why a variant was or was not used.
    pub(in super::super) fn variant_intent(&self) -> ImageVariantIntent {
        ImageVariantIntent::display(self.variant_request(), self.overlay, !self.is_jpeg_format())
    }

    pub(in super::super) fn max_width(&self) -> Option<u32> {
        self.max_width
    }

    pub(in super::super) fn max_height(&self) -> Option<u32> {
        self.max_height
    }

    pub(in super::super) fn width(&self) -> Option<u32> {
        self.width
    }

    pub(in super::super) fn height(&self) -> Option<u32> {
        self.height
    }

    /// Parsed `quality` hint. Emby clients send it as an encoder hint; Lux never picks a tier from
    /// it, and a non-numeric value is ignored.
    pub(in super::super) fn quality(&self) -> Option<u32> {
        self.quality
    }

    pub(in super::super) fn format(&self) -> Option<&str> {
        self.format.as_deref()
    }

    pub(in super::super) fn has_overlay(&self) -> bool {
        self.overlay
    }

    pub(super) fn is_jpeg_format(&self) -> bool {
        self.format.as_deref().is_none_or(|format| {
            format.eq_ignore_ascii_case("jpg") || format.eq_ignore_ascii_case("jpeg")
        })
    }
}

pub(super) fn parse_emby_pixel_hint(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok().filter(|hint| *hint > 0)
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyRefreshQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(
        rename = "Recursive",
        alias = "recursive",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) recursive: Option<bool>,
    /// Emby refresh modes. Clients implement "refresh metadata" and "scan library files" on the
    /// same endpoint and only differ here, so the mode decides which Lux action runs.
    #[serde(rename = "MetadataRefreshMode", alias = "metadataRefreshMode", default)]
    pub(in super::super) metadata_refresh_mode: Option<String>,
    #[serde(rename = "ImageRefreshMode", alias = "imageRefreshMode", default)]
    pub(in super::super) image_refresh_mode: Option<String>,
    /// Emby sets these when the client asked to replace every image/metadata field. Hills sends
    /// the lowercase spelling observed in its string table, so both are accepted.
    #[serde(
        rename = "ReplaceAllMetadata",
        alias = "replaceAllMetadata",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) replace_all_metadata: Option<bool>,
    #[serde(
        rename = "ReplaceAllImages",
        alias = "replaceAllImages",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) replace_all_images: Option<bool>,
}

impl EmbyRefreshQuery {
    /// Whether the client asked for an online metadata pass rather than a filesystem scan.
    ///
    /// Only the parameters Emby documents count as intent. Hills also carries the string
    /// RefreshMetadataMode=FullRefresh, but that name is not an Emby parameter and the captured
    /// screenshot pairing is unknown, so it is ignored instead of flipping a scan into a scrape.
    pub(super) fn wants_full_metadata_refresh(&self) -> bool {
        if self.replace_all_metadata == Some(true) || self.replace_all_images == Some(true) {
            return true;
        }
        [
            self.metadata_refresh_mode.as_deref(),
            self.image_refresh_mode.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|mode| mode.trim().eq_ignore_ascii_case("FullRefresh"))
    }
}

/// Upper bound for one `/Library/Media/Updated` batch.
pub(super) const EMBY_MEDIA_UPDATED_MAX_ENTRIES: usize = 256;

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyMediaUpdatedRequest {
    #[serde(rename = "Updates", alias = "updates", default)]
    pub(in super::super) updates: Vec<EmbyMediaUpdatedEntry>,
}

#[derive(Deserialize)]
pub(in super::super) struct EmbyMediaUpdatedEntry {
    #[serde(rename = "Path", alias = "path", default)]
    pub(in super::super) path: String,
    #[serde(rename = "UpdateType", alias = "updateType", default)]
    pub(in super::super) update_type: String,
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyPersonsQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(in super::super) user_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    pub(in super::super) parent_id: Option<String>,
    #[serde(rename = "PersonTypes", alias = "personTypes", default)]
    pub(in super::super) person_types: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) limit: Option<i64>,
    #[serde(
        rename = "Recursive",
        alias = "recursive",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) recursive: Option<bool>,
    #[serde(rename = "SortBy", alias = "sortBy", default)]
    pub(in super::super) sort_by: Option<String>,
    #[serde(rename = "SortOrder", alias = "sortOrder", default)]
    pub(in super::super) sort_order: Option<String>,
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyPersonQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(in super::super) user_id: Option<String>,
}

pub(in super::super) async fn resolve_emby_user_with_auth(
    headers: &HeaderMap,
    query: &EmbyTokenQuery,
    auth: &EmbyAuthService,
    client_ip: Option<std::net::IpAddr>,
) -> Result<UserRecord, StatusCode> {
    resolve_emby_user_scoped(headers, query, auth, client_ip, false).await
}

pub(super) async fn resolve_emby_user_scoped(
    headers: &HeaderMap,
    query: &EmbyTokenQuery,
    auth: &EmbyAuthService,
    client_ip: Option<std::net::IpAddr>,
    allow_playback_token: bool,
) -> Result<UserRecord, StatusCode> {
    let token = emby_token_from_headers(headers)
        .or_else(|| query.api_key.clone())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let resolved = if allow_playback_token {
        auth.resolve_emby_route_token_with_ip(&token, client_ip)
            .await
    } else {
        auth.resolve_token_with_ip(&token, client_ip).await
    };
    match resolved {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(StatusCode::UNAUTHORIZED),
        Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => {
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(in super::super) fn emby_token_from_headers(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get(super::emby::NORMALIZED_CREDENTIAL_HEADER) {
        return value.to_str().ok().map(str::to_owned);
    }
    headers
        .get("X-Lux-Api-Key")
        .and_then(|value| value.to_str().ok())
        .and_then(emby_token_header_value)
        .or_else(|| {
            headers
                .get("X-Emby-Token")
                .or_else(|| headers.get("X-MediaBrowser-Token"))
                .and_then(|value| value.to_str().ok())
                .and_then(emby_token_header_value)
        })
        .or_else(|| {
            headers
                .get("X-Emby-Authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(emby_authorization_token)
        })
        .or_else(|| {
            headers
                .get("X-Emby-Authentication")
                .and_then(|value| value.to_str().ok())
                .and_then(emby_authorization_token)
        })
        .or_else(|| {
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(emby_token_header_value)
        })
}

pub(in super::super) fn emby_device_info_from_headers(headers: &HeaderMap) -> EmbyDeviceInfo {
    let mut info = EmbyDeviceInfo::default();
    for name in [
        "X-Emby-Authorization",
        "X-Emby-Authentication",
        "Authorization",
    ] {
        let Some(candidate) = headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(EmbyDeviceInfo::parse)
        else {
            continue;
        };
        merge_emby_device_info(&mut info, candidate);
    }
    info
}

pub(in super::super) fn merge_emby_device_info(
    target: &mut EmbyDeviceInfo,
    fallback: EmbyDeviceInfo,
) {
    if target.client.is_empty() {
        target.client = fallback.client;
    }
    if target.device.is_empty() {
        target.device = fallback.device;
    }
    if target.device_id.is_empty() {
        target.device_id = fallback.device_id;
    }
    if target.version.is_empty() {
        target.version = fallback.version;
    }
    if target.user_id.is_none() {
        target.user_id = fallback.user_id;
    }
}

pub(in super::super) fn emby_token_header_value(value: &str) -> Option<String> {
    let value = value.trim();
    if let Some(token) = value.strip_prefix("Bearer ") {
        return (!token.is_empty()).then(|| token.to_owned());
    }
    emby_authorization_token(value).or_else(|| (!value.is_empty()).then(|| value.to_owned()))
}

pub(in super::super) fn emby_authorization_token(value: &str) -> Option<String> {
    let parameters = value
        .split_once(' ')
        .map_or(value, |(_, parameters)| parameters);
    parameters.split(',').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("Token") {
            return None;
        }
        let token = value.trim().trim_matches('"');
        (!token.is_empty()).then(|| token.to_owned())
    })
}

pub(in super::super) async fn require_emby_user(
    headers: &HeaderMap,
    state: &ReadyAppState,
    api_key: Option<&str>,
) -> Result<UserRecord, StatusCode> {
    require_emby_user_with_ip(headers, state, api_key)
        .await
        .map(|(user, _)| user)
}

pub(in super::super) async fn require_emby_user_with_ip(
    headers: &HeaderMap,
    state: &ReadyAppState,
    api_key: Option<&str>,
) -> Result<(UserRecord, Option<std::net::IpAddr>), StatusCode> {
    let query = EmbyTokenQuery {
        api_key: api_key.map(str::to_owned),
        tag: None,
        fields: None,
        active_within_seconds: None,
    };
    require_emby_user_with_query_and_ip(headers, state, &query).await
}

pub(in super::super) async fn require_emby_user_with_query_and_ip(
    headers: &HeaderMap,
    state: &ReadyAppState,
    query: &EmbyTokenQuery,
) -> Result<(UserRecord, Option<std::net::IpAddr>), StatusCode> {
    let auth = state.emby_auth();
    let client_ip = super::request_access_ip(headers, state)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let user = resolve_emby_user_with_auth(headers, query, auth, client_ip).await?;
    if state.remote_access.is_remote_address(client_ip) && !user.can_remote_access {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(token) = emby_token_from_headers(headers).or_else(|| query.api_key.clone()) {
        record_emby_device_access(
            headers,
            state,
            auth,
            &token,
            &user.id.to_string(),
            client_ip,
        )
        .await;
    }
    Ok((user, client_ip))
}

pub(in super::super) async fn require_emby_principal(
    headers: &HeaderMap,
    state: &ReadyAppState,
    api_key: Option<&str>,
) -> Result<crate::auth::users::AuthenticationPrincipal, StatusCode> {
    require_emby_principal_allowing_playback_tokens(headers, state, api_key, false).await
}

/// Principal check for routes that belong to the playback allow-list. Only those routes accept a
/// playback-only token; the router has already rejected every other Emby path for such a token.
pub(in super::super) async fn require_playback_route_principal(
    headers: &HeaderMap,
    state: &ReadyAppState,
    api_key: Option<&str>,
) -> Result<crate::auth::users::AuthenticationPrincipal, StatusCode> {
    require_emby_principal_allowing_playback_tokens(headers, state, api_key, true).await
}

pub(super) async fn require_emby_principal_allowing_playback_tokens(
    headers: &HeaderMap,
    state: &ReadyAppState,
    api_key: Option<&str>,
    allow_playback_token: bool,
) -> Result<crate::auth::users::AuthenticationPrincipal, StatusCode> {
    let query = EmbyTokenQuery {
        api_key: api_key.map(str::to_owned),
        tag: None,
        fields: None,
        active_within_seconds: None,
    };
    require_emby_principal_scoped(headers, state, &query, allow_playback_token).await
}

pub(in super::super) async fn require_emby_principal_with_query(
    headers: &HeaderMap,
    state: &ReadyAppState,
    query: &EmbyTokenQuery,
) -> Result<crate::auth::users::AuthenticationPrincipal, StatusCode> {
    require_emby_principal_scoped(headers, state, query, false).await
}

pub(super) async fn require_emby_principal_scoped(
    headers: &HeaderMap,
    state: &ReadyAppState,
    query: &EmbyTokenQuery,
    allow_playback_token: bool,
) -> Result<crate::auth::users::AuthenticationPrincipal, StatusCode> {
    let auth = state.emby_auth();
    let token = emby_token_from_headers(headers)
        .or_else(|| query.api_key.clone())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let is_playback_token = crate::auth::emby::is_playback_token(&token);
    if is_playback_token && !allow_playback_token {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // Resolve the trusted client address once, before the credential is resolved: the same
    // address feeds the access rules and the remote-access policy, and every credential type
    // (shared admin API key, Emby token, playback token) is judged by it.
    let client_ip = super::request_access_ip(headers, state)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Playback-only tokens (`luxpb_`) can never be a shared admin API key (`lux_`).
    let principal = if is_playback_token {
        None
    } else {
        let service = state.admin_api_key();
        match service.resolve_principal(&token).await {
            Ok(Some(principal)) => Some(principal),
            Ok(None) => None,
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    let principal = if let Some(principal) = principal {
        principal
    } else {
        let resolved = if allow_playback_token {
            auth.resolve_emby_route_token_with_ip(&token, client_ip)
                .await
        } else {
            auth.resolve_token_with_ip(&token, client_ip).await
        };
        match resolved {
            Ok(Some(user)) => crate::auth::users::AuthenticationPrincipal::User(user),
            Ok(None) => return Err(StatusCode::UNAUTHORIZED),
            Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    };
    if state.remote_access.is_remote_address(client_ip) && !principal.can_remote_access() {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(user) = principal.user() {
        record_emby_device_access(
            headers,
            state,
            auth,
            &token,
            &user.id.to_string(),
            client_ip,
        )
        .await;
    }
    Ok(principal)
}

pub(super) async fn record_emby_device_access(
    headers: &HeaderMap,
    state: &ReadyAppState,
    auth: &EmbyAuthService,
    token: &str,
    user_id: &str,
    client_ip: Option<std::net::IpAddr>,
) {
    let Some(claim) = auth.try_claim_device_access_refresh(token) else {
        return;
    };
    let device = match auth.device_info(token).await {
        Ok(Some(device)) => device,
        Ok(None) => {
            auth.restore_device_access_refresh(claim);
            return;
        }
        Err(_) => {
            auth.restore_device_access_refresh(claim);
            tracing::warn!("failed to read Emby device for user activity");
            return;
        }
    };
    let Some(device_id) = bounded_emby_device_field(&device.device_id) else {
        return;
    };
    let database = state.database();
    let device_name = bounded_emby_device_field(&device.device);
    let client_name = bounded_emby_device_field(&device.client);
    let client_version = bounded_emby_device_field(&device.version);
    let detected_platform = lux_platform_from_request(headers, client_name.as_deref());
    let last_remote_ip = client_ip.map(|ip| ip.to_string());
    if database
        .upsert_user_device(NewUserDeviceObservation {
            user_id,
            device_id: &device_id,
            device_name: device_name.as_deref(),
            device_type: detected_platform.as_deref().or(Some("EMBY")),
            client_name: client_name.as_deref().unwrap_or("Unknown"),
            client_version: client_version.as_deref(),
            last_remote_ip: last_remote_ip.as_deref(),
            seen_at: super::playback::current_unix_timestamp(),
        })
        .await
        .is_err()
    {
        auth.restore_device_access_refresh(claim);
        tracing::warn!("failed to update Emby user device activity");
    }
}

pub(in super::super) fn emby_access_principal(
    principal: &crate::auth::users::AuthenticationPrincipal,
    target_user_id: Option<&str>,
) -> Result<AccessPrincipal, StatusCode> {
    let target_user_id = target_user_id
        .map(str::parse::<UserId>)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Some(user) = principal.user() {
        if target_user_id.is_some_and(|target_user_id| !user.is_admin && target_user_id != user.id)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(AccessPrincipal::new(
            target_user_id.unwrap_or(user.id),
            user.is_admin,
        ))
    } else {
        Ok(AccessPrincipal::server_admin(target_user_id))
    }
}

pub(in super::super) async fn emby_access_principal_for_target(
    state: &ReadyAppState,
    principal: &crate::auth::users::AuthenticationPrincipal,
    target_user_id: Option<&str>,
) -> Result<AccessPrincipal, StatusCode> {
    let access_principal = emby_access_principal(principal, target_user_id)?;
    let Some(target_user_id) = access_principal.user_id else {
        return Ok(access_principal);
    };
    if principal.user_id() == Some(target_user_id) {
        return Ok(access_principal);
    }
    let auth = state.emby_auth();
    match auth.user_by_id(&target_user_id.to_string()).await {
        Ok(Some(user)) if !user.is_disabled => Ok(access_principal),
        Ok(Some(_) | None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

pub(in super::super) async fn emby_logout(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> StatusCode {
    let auth = state.emby_auth();
    let token = emby_token_from_headers(&headers).or(query.api_key);
    let Some(token) = token else {
        return StatusCode::UNAUTHORIZED;
    };
    match auth.logout(&token).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Loads restriction and library-access state for the users that are about to be serialized.
pub(super) async fn emby_user_access_snapshots(
    state: &ReadyAppState,
    users: &[UserRecord],
) -> std::collections::HashMap<String, crate::storage::UserAccessSnapshot> {
    let database = state.database();
    let user_ids = users
        .iter()
        .map(|user| user.id.to_string())
        .collect::<Vec<_>>();
    if user_ids.is_empty() {
        return std::collections::HashMap::new();
    }
    database
        .list_user_access_snapshots(&user_ids)
        .await
        .unwrap_or_default()
}

pub(super) fn emby_user_json(
    user: &UserRecord,
    server_id: &str,
    server_name: &str,
    configuration: Value,
    snapshot: Option<&crate::storage::UserAccessSnapshot>,
) -> Value {
    json!({
        "Id": user.id.to_string(),
        "ServerId": server_id,
        "ServerName": server_name,
        "Name": user.display_name,
        "HasPassword": user.has_password,
        "HasConfiguredPassword": user.has_password,
        "HasConfiguredEasyPassword": false,
        "EnableAutoLogin": false,
        "LastLoginDate": emby_user_date(user.last_login_at),
        "LastActivityDate": emby_user_date(user.last_activity_at),
        "Configuration": configuration,
        "Policy": emby_user_policy_json(user, snapshot),
    })
}

pub(super) fn emby_user_date(timestamp: Option<i64>) -> Value {
    timestamp
        .and_then(|timestamp| OffsetDateTime::from_unix_timestamp(timestamp).ok())
        .and_then(|timestamp| timestamp.format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

async fn load_emby_user_configuration_raw(
    state: &ReadyAppState,
    user: &UserRecord,
) -> (Option<String>, bool) {
    let database = state.database();
    let user_id = user.id.to_string();
    tokio::join!(
        async {
            database
                .find_user_emby_configuration(&user_id)
                .await
                .ok()
                .flatten()
        },
        async {
            if user.is_admin {
                false
            } else {
                database
                    .cached_force_admin_library_order()
                    .await
                    .unwrap_or(false)
            }
        },
    )
}

pub(super) async fn emby_user_configuration(
    state: &ReadyAppState,
    user: &UserRecord,
    ordered_views: &[String],
) -> Value {
    let (stored, force_admin_library_order) = load_emby_user_configuration_raw(state, user).await;
    emby_user_configuration_from_stored(
        stored.as_deref(),
        user,
        ordered_views,
        force_admin_library_order,
    )
}

pub(super) fn emby_user_configuration_from_stored(
    serialized: Option<&str>,
    user: &UserRecord,
    ordered_views: &[String],
    force_admin_library_order: bool,
) -> Value {
    let mut configuration = emby_user_configuration_json(ordered_views);
    if let Some(serialized) = serialized
        && let Ok(stored) = serde_json::from_str::<Value>(serialized)
    {
        merge_emby_json_object(&mut configuration, stored);
    }
    if !user.is_admin
        && force_admin_library_order
        && let Some(object) = configuration.as_object_mut()
    {
        object.insert("OrderedViews".to_owned(), json!(ordered_views));
    }
    normalize_emby_ordered_views(&mut configuration);
    configuration
}

pub(super) fn normalize_emby_ordered_views(configuration: &mut Value) {
    let Some(views) = configuration
        .as_object_mut()
        .and_then(|object| object.get_mut("OrderedViews"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for view in views {
        if let Value::String(view_id) = view {
            *view_id = emby_public_id(view_id);
        }
    }
}

pub(super) fn merge_emby_json_object(target: &mut Value, overlay: Value) {
    let (Some(target), Value::Object(overlay)) = (target.as_object_mut(), overlay) else {
        return;
    };
    for (key, value) in overlay {
        target.insert(key, value);
    }
}

pub(super) fn emby_user_configuration_json(ordered_views: &[String]) -> Value {
    json!({
        "AudioLanguagePreference": "",
        "PlayDefaultAudioTrack": true,
        "SubtitleLanguagePreference": "",
        "DisplayMissingEpisodes": false,
        "GroupedFolders": [],
        "SubtitleMode": "Default",
        "DisplayCollectionsView": true,
        "EnableLocalPassword": false,
        "OrderedViews": ordered_views,
        "LatestItemsExcludes": [],
        "MyMediaExcludes": [],
        "HidePlayedInLatest": false,
        "RememberAudioSelections": true,
        "RememberSubtitleSelections": true,
        "EnableNextEpisodeAutoPlay": true,
    })
}

/// Maps Lux rating labels onto Emby's numeric parental rating scale (best effort).
///
/// Emby compares `MaxParentalRating` with its own numeric official ratings, so only the common
/// motion-picture and TV labels are translated; anything else stays unspecified.
pub(super) fn emby_parental_rating(rating: Option<&str>) -> Option<i64> {
    let rating = rating?.trim().to_ascii_uppercase();
    let value = match rating.as_str() {
        "G" | "TV-Y" | "TV-Y7" | "U" => 1,
        "PG" | "TV-G" | "TV-PG" => 2,
        "PG-13" | "TV-14" => 3,
        "R" => 4,
        "NC-17" | "TV-MA" => 5,
        "X" => 6,
        _ => return None,
    };
    Some(value)
}

pub(super) fn emby_user_policy_json(
    user: &UserRecord,
    snapshot: Option<&crate::storage::UserAccessSnapshot>,
) -> Value {
    let restrictions = snapshot.and_then(|snapshot| snapshot.restrictions.as_ref());
    let blocked_tags = restrictions
        .map(|restrictions| restrictions.blocked_tags.clone())
        .unwrap_or_default();
    let max_parental_rating = restrictions
        .and_then(|restrictions| emby_parental_rating(restrictions.maximum_rating.as_deref()));
    let block_unrated_items =
        if restrictions.is_some_and(|restrictions| !restrictions.allow_unrated) {
            json!(["Movie", "Series", "Episode"])
        } else {
            json!([])
        };
    let (enable_all_folders, enabled_folders) = match snapshot {
        Some(snapshot)
            if snapshot
                .library_access_mode
                .eq_ignore_ascii_case("SELECTED") =>
        {
            (
                false,
                snapshot
                    .library_ids
                    .iter()
                    .map(|library_id| json!(emby_public_id(library_id)))
                    .collect::<Vec<_>>(),
            )
        }
        Some(snapshot) if snapshot.library_access_mode.eq_ignore_ascii_case("NONE") => {
            (false, Vec::new())
        }
        _ => (true, Vec::new()),
    };
    json!({
        "IsAdministrator": user.is_admin,
        "IsHidden": false,
        "IsHiddenRemotely": false,
        "IsDisabled": user.is_disabled,
        "MaxParentalRating": max_parental_rating,
        "BlockedTags": blocked_tags,
        "EnableUserPreferenceAccess": true,
        "AccessSchedules": [],
        "BlockUnratedItems": block_unrated_items,
        "EnableRemoteControlOfOtherUsers": false,
        "EnableSharedDeviceControl": true,
        "EnableRemoteAccess": user.can_remote_access,
        "EnableLiveTvManagement": false,
        "EnableLiveTvAccess": false,
        "EnableMediaPlayback": true,
        "EnableAudioPlaybackTranscoding": false,
        "EnableVideoPlaybackTranscoding": false,
        "EnablePlaybackRemuxing": false,
        "EnableContentDeletion": false,
        "EnableContentDeletionFromFolders": [],
        "EnableContentDownloading": user.can_download,
        "EnableSubtitleDownloading": false,
        "EnableSubtitleManagement": false,
        "EnableSyncTranscoding": false,
        "EnableMediaConversion": false,
        "EnabledDevices": [],
        "EnableAllDevices": true,
        "EnabledChannels": [],
        "EnableAllChannels": false,
        "EnabledFolders": enabled_folders,
        "EnableAllFolders": enable_all_folders,
        "InvalidLoginAttemptCount": 0,
        "EnablePublicSharing": false,
        "BlockedMediaFolders": [],
        "BlockedChannels": [],
        "RemoteClientBitrateLimit": 0,
        "AuthenticationProviderId": "Lux",
        "ExcludedSubFolders": [],
        "DisablePremiumFeatures": true,
    })
}

pub(super) fn emby_login_session_json(
    result: &crate::auth::emby::EmbyAuthResult,
    server_id: &str,
) -> Value {
    json!({
        "Id": result.session_id,
        "ServerId": server_id,
        "UserId": result.user.id.to_string(),
        "UserName": result.user.display_name,
        "Client": result.device.client,
        "DeviceId": result.device.device_id,
        "DeviceName": result.device.device,
        "DeviceType": result.device.device,
        "ApplicationVersion": result.device.version,
        "AdditionalUsers": [],
        "PlayableMediaTypes": ["Audio", "Video"],
        "SupportedCommands": [],
        "SupportsRemoteControl": false,
        "RemoteEndPoint": "",
        "UserPrimaryImageTag": serde_json::Value::Null,
        "AppIconUrl": serde_json::Value::Null,
        "PlaylistItemId": serde_json::Value::Null,
        "PlayState": {},
        "Capabilities": {},
    })
}
