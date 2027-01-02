use super::*;

use crate::application::discover::images::DiscoverImageError;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct LuxDiscoverChartsQuery {
    lang: Option<String>,
}

pub(super) async fn lux_discover_charts(
    WebUser(user): WebUser,
    Query(query): Query<LuxDiscoverChartsQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let response = state
        .discover()
        .get_charts(principal, query.lang.as_deref())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    let body = Json(response).into_response();
    let (mut parts, body) = body.into_parts();
    parts.headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    Ok(Response::from_parts(parts, body))
}

pub(super) async fn lux_discover_charts_refresh(
    WebCsrfUser(user): WebCsrfUser,
    Query(query): Query<LuxDiscoverChartsQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let response = state
        .discover()
        .refresh_charts(principal, query.lang.as_deref())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    let body = Json(response).into_response();
    let (mut parts, body) = body.into_parts();
    parts
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(Response::from_parts(parts, body))
}

pub(super) async fn lux_discover_tmdb_image(
    WebUser(_user): WebUser,
    Path((size, path)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let cached = state
        .discover()
        .fetch_tmdb_image(&size, &path)
        .await
        .map_err(map_discover_image_error)?;
    Ok(discover_image_response(cached.content_type, cached.bytes))
}

pub(super) async fn lux_discover_remote_image(
    WebUser(_user): WebUser,
    Path(token): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let cached = state
        .discover()
        .fetch_remote_image(&token)
        .await
        .map_err(map_discover_image_error)?;
    Ok(discover_image_response(cached.content_type, cached.bytes))
}

fn map_discover_image_error(err: DiscoverImageError) -> StatusCode {
    match err {
        DiscoverImageError::InvalidRequest => StatusCode::BAD_REQUEST,
        DiscoverImageError::NotFound => StatusCode::NOT_FOUND,
        DiscoverImageError::UpstreamFailed => StatusCode::BAD_GATEWAY,
    }
}

fn discover_image_response(content_type: &'static str, bytes: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static(content_type))
        .header(
            CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=86400, immutable"),
        )
        .header(
            "x-content-type-options",
            HeaderValue::from_static("nosniff"),
        )
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
