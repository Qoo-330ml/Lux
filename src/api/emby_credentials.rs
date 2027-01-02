use super::*;

#[derive(Default)]
struct QueryCredential {
    value: Option<String>,
    repeated: bool,
}

impl QueryCredential {
    fn add(&mut self, value: String) {
        self.repeated |= self.value.is_some();
        self.value = Some(value);
    }

    fn selected(&self) -> Option<Result<std::borrow::Cow<'_, str>, StatusCode>> {
        if self.repeated {
            return Some(Err(StatusCode::UNAUTHORIZED));
        }
        self.value
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| Ok(std::borrow::Cow::Borrowed(value)))
    }
}

#[derive(Default)]
struct QueryCredentials<'a> {
    emby: QueryCredential,
    api_key: QueryCredential,
    legacy_api_key: QueryCredential,
    legacy_media_browser: QueryCredential,
    remaining: std::borrow::Cow<'a, str>,
    stripped_any: bool,
}

enum CredentialSlot {
    Emby,
    ApiKey,
    LegacyApiKey,
    LegacyMediaBrowser,
}

impl<'a> QueryCredentials<'a> {
    fn parse(raw: &'a str) -> Self {
        let mut credentials = Self::default();
        let mut remaining: Option<Vec<&'a str>> = None;
        let mut part_index = 0usize;
        for part in raw.split('&') {
            let Some((name, value)) = url::form_urlencoded::parse(part.as_bytes()).next() else {
                if let Some(retained) = remaining.as_mut() {
                    retained.push(part);
                }
                part_index += 1;
                continue;
            };
            let slot = if name.eq_ignore_ascii_case("X-Emby-Token") {
                Some(CredentialSlot::Emby)
            } else if name.eq_ignore_ascii_case("api_key") {
                Some(CredentialSlot::ApiKey)
            } else if name.eq_ignore_ascii_case("apiKey") {
                Some(CredentialSlot::LegacyApiKey)
            } else if name.eq_ignore_ascii_case("X-MediaBrowser-Token") {
                Some(CredentialSlot::LegacyMediaBrowser)
            } else {
                None
            };
            if let Some(slot) = slot {
                if remaining.is_none() {
                    let mut retained = Vec::with_capacity(part_index);
                    retained.extend(raw.split('&').take(part_index));
                    remaining = Some(retained);
                }
                credentials.stripped_any = true;
                let value = value.into_owned();
                match slot {
                    CredentialSlot::Emby => credentials.emby.add(value),
                    CredentialSlot::ApiKey => credentials.api_key.add(value),
                    CredentialSlot::LegacyApiKey => credentials.legacy_api_key.add(value),
                    CredentialSlot::LegacyMediaBrowser => {
                        credentials.legacy_media_browser.add(value)
                    }
                }
            } else if let Some(retained) = remaining.as_mut() {
                // Retain exact encoding and order, including repeated non-auth parameters.
                retained.push(part);
            }
            part_index += 1;
        }
        credentials.remaining = match remaining {
            Some(retained) => std::borrow::Cow::Owned(retained.join("&")),
            None => std::borrow::Cow::Borrowed(raw),
        };
        credentials
    }

    fn select_from_headers<'b>(
        headers: &'b HeaderMap,
    ) -> Result<Option<std::borrow::Cow<'b, str>>, StatusCode> {
        let header = |name: &str, parse: fn(&str) -> Option<&str>| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(parse)
                .map(|value| Ok(std::borrow::Cow::Borrowed(value)))
        };
        header("X-Emby-Token", emby_token_header_value_str)
            .or_else(|| header("X-Emby-Authorization", emby_authorization_token_str))
            .or_else(|| header("Authorization", emby_authorization_token_str))
            .or_else(|| header("X-MediaBrowser-Token", emby_token_header_value_str))
            .or_else(|| header("X-Lux-Api-Key", emby_token_header_value_str))
            .or_else(|| header("X-Emby-Authentication", emby_authorization_token_str))
            .or_else(|| header("Authorization", emby_token_header_value_str))
            .transpose()
    }

    fn select<'b>(
        &'b self,
        headers: &'b HeaderMap,
    ) -> Result<Option<std::borrow::Cow<'b, str>>, StatusCode> {
        let header = |name: &str, parse: fn(&str) -> Option<&str>| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(parse)
                .map(|value| Ok(std::borrow::Cow::Borrowed(value)))
        };
        // Measured against official Emby 4.10.1.0. Select before validating: an
        // invalid higher-priority credential must never fall back to a valid lower one.
        header("X-Emby-Token", emby_token_header_value_str)
            .or_else(|| self.emby.selected())
            .or_else(|| header("X-Emby-Authorization", emby_authorization_token_str))
            .or_else(|| header("Authorization", emby_authorization_token_str))
            .or_else(|| header("X-MediaBrowser-Token", emby_token_header_value_str))
            .or_else(|| self.api_key.selected())
            // Retain existing Lux extensions only when standard sources are empty.
            .or_else(|| header("X-Lux-Api-Key", emby_token_header_value_str))
            .or_else(|| header("X-Emby-Authentication", emby_authorization_token_str))
            .or_else(|| header("Authorization", emby_token_header_value_str))
            .or_else(|| self.legacy_api_key.selected())
            .or_else(|| self.legacy_media_browser.selected())
            .transpose()
    }
}

fn emby_authorization_token_str(value: &str) -> Option<&str> {
    let parameters = value
        .split_once(' ')
        .map_or(value, |(_, parameters)| parameters);
    parameters.split(',').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("Token") {
            return None;
        }
        let token = value.trim().trim_matches('"');
        (!token.is_empty()).then_some(token)
    })
}

fn emby_token_header_value_str(value: &str) -> Option<&str> {
    let value = value.trim();
    if let Some(token) = value.strip_prefix("Bearer ") {
        return (!token.is_empty()).then_some(token);
    }
    emby_authorization_token_str(value).or_else(|| (!value.is_empty()).then_some(value))
}

pub(super) async fn normalize_credentials(mut request: Request<Body>, next: Next) -> Response {
    request.headers_mut().remove(NORMALIZED_CREDENTIAL_HEADER);
    let (header_value, stripped_remaining) = match request.uri().query() {
        None => match QueryCredentials::select_from_headers(request.headers()) {
            Ok(Some(token)) => {
                if crate::auth::emby::is_playback_token(&token)
                    && !playback_token_may_call(&token, request.uri().path())
                {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                let Ok(value) = HeaderValue::from_str(&token) else {
                    return StatusCode::UNAUTHORIZED.into_response();
                };
                (Some(value), None)
            }
            Ok(None) => (None, None),
            Err(status) => return status.into_response(),
        },
        Some(raw_query) => {
            let query = QueryCredentials::parse(raw_query);
            let value = match query.select(request.headers()) {
                Ok(Some(token)) => {
                    if crate::auth::emby::is_playback_token(&token)
                        && !playback_token_may_call(&token, request.uri().path())
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let Ok(value) = HeaderValue::from_str(&token) else {
                        return StatusCode::UNAUTHORIZED.into_response();
                    };
                    Some(value)
                }
                Ok(None) => None,
                Err(status) => return status.into_response(),
            };
            let stripped_remaining = query.stripped_any.then(|| query.remaining.into_owned());
            (value, stripped_remaining)
        }
    };
    if let Some(value) = header_value {
        request
            .headers_mut()
            .insert(NORMALIZED_CREDENTIAL_HEADER, value);
    }
    if let Some(remaining) = stripped_remaining {
        // Query DTOs receive only non-credential data, preventing Serde alias collisions.
        let path_and_query = if remaining.is_empty() {
            request.uri().path().to_owned()
        } else {
            format!("{}?{}", request.uri().path(), remaining)
        };
        let Ok(path_and_query) = path_and_query.parse() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut parts = request.uri().clone().into_parts();
        parts.path_and_query = Some(path_and_query);
        let Ok(uri) = axum::http::Uri::from_parts(parts) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        *request.uri_mut() = uri;
    }
    next.run(request).await
}

/// Emby paths a playback-only token may call.
///
/// These are exactly what a 302 proxy needs in order to resolve the original `.strm` target: the
/// item lookup that exposes `MediaSources[].Path`, and the media endpoints themselves. The list is
/// intentionally closed: an unknown path is rejected rather than handed to a handler.
#[cfg(test)]
pub(super) fn is_playback_allow_listed_path(path: &str) -> bool {
    playback_allow_listed_item(path).is_some()
}

/// Whether a playback-only `token` may call `path`: the path must be on the allow-list and, when
/// it addresses an item, that item must be the one the token was issued for.
pub(super) fn playback_token_may_call(token: &str, path: &str) -> bool {
    match playback_allow_listed_item(path) {
        None => false,
        Some(None) => true,
        Some(Some(item)) => crate::auth::emby::playback_token_item(token)
            .is_some_and(|bound| bound.eq_ignore_ascii_case(item)),
    }
}

/// `None` when `path` is not on the playback allow-list, `Some(None)` for allow-listed paths that
/// address no item (`Auth/Keys`) and `Some(Some(id))` with the item id segment otherwise.
fn playback_allow_listed_item(path: &str) -> Option<Option<&str>> {
    let path = path.trim();
    // Both the `/emby/...` mount and the legacy root-path Emby routes are served by the same
    // router, so either prefix is accepted. Everything else (Lux API, Web assets, SPA fallback)
    // rejects the token outright.
    let relative = strip_emby_prefix(path)?;
    if relative.is_empty() {
        return None;
    }
    let mut segments = [""; 4];
    let mut len = 0usize;
    for segment in relative.split('/') {
        if len == segments.len() {
            return None;
        }
        segments[len] = segment;
        len += 1;
    }
    // Emby clients and proxies are not consistent about casing, and the router normalises static
    // segments case-insensitively. Match the same way so the allow-list never disagrees with the
    // route the request will actually reach.
    if let [head, leaf] = &segments[..len]
        && head.eq_ignore_ascii_case("auth")
        && leaf.eq_ignore_ascii_case("keys")
    {
        return Some(None);
    }
    match &segments[..len] {
        [head, item, rest @ ..]
            if head.eq_ignore_ascii_case("videos")
                && !item.is_empty()
                && is_playable_media_tail(rest) =>
        {
            Some(Some(item))
        }
        [head, item] if head.eq_ignore_ascii_case("items") && !item.is_empty() => Some(Some(item)),
        [head, user, leaf, item]
            if head.eq_ignore_ascii_case("users")
                && leaf.eq_ignore_ascii_case("items")
                && !user.is_empty()
                && !item.is_empty() =>
        {
            Some(Some(item))
        }
        _ => None,
    }
}

fn strip_emby_prefix(path: &str) -> Option<&str> {
    let path = path.strip_prefix('/')?;
    match path.split_once('/') {
        Some((first, rest)) if first.eq_ignore_ascii_case("emby") => Some(rest),
        _ => Some(path),
    }
}

/// Accepts `stream`, `stream.{container}`, `original`, `original.{container}` and the optional
/// `{media_source_id}` path segment Emby clients insert before them.
fn is_playable_media_tail(rest: &[&str]) -> bool {
    match rest {
        [endpoint] => is_playable_media_endpoint(endpoint),
        // `{media_source_id}` is optional, but it never appears together with a container suffix.
        [_media_source_id, endpoint] => is_playable_media_endpoint(endpoint),
        _ => false,
    }
}

fn is_playable_media_endpoint(endpoint: &str) -> bool {
    let (name, container) = match endpoint.split_once('.') {
        Some((name, container)) => (name, Some(container)),
        None => (endpoint, None),
    };
    if !name.eq_ignore_ascii_case("stream") && !name.eq_ignore_ascii_case("original") {
        return false;
    }
    container.is_none_or(|container| {
        !container.is_empty() && container.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_normalization_retains_noncredential_encoding_and_duplicates() {
        let query = QueryCredentials::parse(
            "Fields=Path%2CMediaSources&%58-Emby-Token=user&MediaSourceId=first&api_key=proxy&MediaSourceId=second&opaque=a%2Bb+%26%3D",
        );
        assert_eq!(
            query
                .select(&HeaderMap::new())
                .map(|v| v.map(std::borrow::Cow::into_owned)),
            Ok(Some("user".to_owned()))
        );
        assert_eq!(
            query.remaining,
            "Fields=Path%2CMediaSources&MediaSourceId=first&MediaSourceId=second&opaque=a%2Bb+%26%3D"
        );
    }

    #[test]
    fn selected_query_credential_is_opaque_and_not_a_header_authorization_value() {
        let query = QueryCredentials::parse("api_key=Bearer+user");
        assert_eq!(
            query
                .select(&HeaderMap::new())
                .map(|v| v.map(std::borrow::Cow::into_owned)),
            Ok(Some("Bearer user".to_owned()))
        );
    }

    #[test]
    fn repeated_selected_source_is_rejected_even_if_an_occurrence_is_empty() {
        let query = QueryCredentials::parse("api_key=&API_KEY=user");
        assert_eq!(
            query.select(&HeaderMap::new()),
            Err(StatusCode::UNAUTHORIZED)
        );
        let mut headers = HeaderMap::new();
        headers.insert("X-Emby-Token", HeaderValue::from_static("header"));
        assert_eq!(
            query
                .select(&headers)
                .map(|v| v.map(std::borrow::Cow::into_owned)),
            Ok(Some("header".to_owned()))
        );
    }

    #[test]
    fn playback_token_is_confined_to_its_item() {
        let token = "luxpb_123456_abcDEF-_xyz";
        for path in [
            "/emby/Items/123456",
            "/emby/Users/admin/Items/123456",
            "/emby/Videos/123456/stream.mkv",
            "/emby/Videos/123456/mediasource_9/stream",
            "/emby/Auth/Keys",
        ] {
            assert!(playback_token_may_call(token, path), "{path}");
        }
        for path in [
            "/emby/Items/654321",
            "/emby/Users/admin/Items/654321",
            "/emby/Videos/654321/stream",
            "/emby/Videos/654321/123456/stream",
            "/emby/Items/1234567",
            "/emby/Items/12345",
            "/emby/Users/admin/Items/456",
        ] {
            assert!(!playback_token_may_call(token, path), "{path}");
        }
        // A token without a bound item can call nothing that addresses an item.
        assert!(!playback_token_may_call("luxpb_", "/emby/Items/1"));
        assert!(!playback_token_may_call(
            "luxpb_nounderscore",
            "/emby/Items/1"
        ));
        assert!(playback_token_may_call(
            "luxpb_nounderscore",
            "/emby/Auth/Keys"
        ));
    }

    #[test]
    fn playback_allow_list_covers_what_a_302_proxy_calls() {
        for path in [
            "/emby/Items/123456",
            "/Items/123456",
            "/EMBY/items/123456",
            "/emby/Users/admin/Items/123456",
            "/emby/Videos/123456/stream",
            "/emby/Videos/123456/stream.mkv",
            "/Videos/123456/stream.mp4",
            "/emby/Videos/123456/123456/stream",
            "/emby/Videos/123456/mediasource_123456/stream.mp4",
            "/emby/Videos/123456/original",
            "/emby/Videos/123456/original.strm",
            "/emby/Auth/Keys",
        ] {
            assert!(is_playback_allow_listed_path(path), "{path}");
        }
    }

    #[test]
    fn playback_allow_list_rejects_everything_else() {
        for path in [
            "/",
            "/emby",
            "/emby/",
            "/Users",
            "/emby/Users",
            "/emby/Users/New",
            "/emby/System/Info",
            "/emby/Sessions",
            "/emby/Items",
            "/emby/Items/123456/Refresh",
            "/emby/Items/123456/Children",
            "/emby/Items/123456/Images/Primary",
            "/emby/Items/123456/PlaybackInfo",
            "/emby/Items/123456/Download",
            "/emby/Videos/123456/Download",
            "/emby/Videos/123456/master.m3u8",
            "/emby/Videos/123456/Subtitles/1/Stream",
            "/emby/Videos/123456/transcoding/abc/index.m3u8",
            "/emby/Library/Refresh",
            "/emby/not-a-route",
            "/api/v1/items/123456",
            "/api/v1/playback/bootstrap",
            "/Videos",
            "/Assets/app.js",
        ] {
            assert!(!is_playback_allow_listed_path(path), "{path}");
        }
    }

    #[test]
    fn query_parse_borrows_unchanged_query_when_no_credential_params_present() {
        let raw = "Fields=Path%2CMediaSources&Limit=50&SortBy=SortName";
        let query = QueryCredentials::parse(raw);
        assert!(!query.stripped_any);
        assert!(matches!(query.remaining, std::borrow::Cow::Borrowed(s) if s == raw));
        assert_eq!(query.select(&HeaderMap::new()), Ok(None));
    }

    #[tokio::test]
    async fn normalize_credentials_fast_paths_no_query_and_non_credential_query() {
        use axum::{Router, middleware::from_fn, routing::get};
        use tower::ServiceExt;

        let router = Router::new()
            .route(
                "/emby/Items",
                get(|request: Request<Body>| async move {
                    let normalized = request
                        .headers()
                        .get(NORMALIZED_CREDENTIAL_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let uri = request.uri().to_string();
                    format!("{normalized}|{uri}")
                }),
            )
            .layer(from_fn(normalize_credentials));

        // 1. No query string + header auth: URI untouched, header normalized.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Items")
                    .header("X-Emby-Token", "hdr-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(body.as_ref(), b"hdr-token|/emby/Items");

        // 2. Non-credential query string + header auth: query preserved verbatim without rebuild.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Items?Fields=Overview%2CPath&Limit=25")
                    .header("X-Emby-Token", "hdr-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(
            body.as_ref(),
            b"hdr-token|/emby/Items?Fields=Overview%2CPath&Limit=25"
        );

        // 3. Query credential is stripped while retaining non-credential query params.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Items?Fields=Overview&api_key=q-token&Limit=10")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(
            body.as_ref(),
            b"q-token|/emby/Items?Fields=Overview&Limit=10"
        );

        // 4. Only query credential removes the `?` suffix completely.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Items?api_key=only-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(body.as_ref(), b"only-token|/emby/Items");

        // 5. Duplicate query credential is still rejected with 401.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/emby/Items?api_key=a&API_KEY=b")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
