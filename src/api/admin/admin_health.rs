use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new().route("/api/v1/admin/health", get(admin_health))
}

pub(crate) async fn admin_health(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let payload = admin_health_payload(&state).await?;
    let mut response = Json(payload).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(crate) async fn admin_health_payload(state: &ReadyAppState) -> Result<Value, StatusCode> {
    let database = state.database();
    let report = admin_health_report(
        database,
        state.config_dir.as_deref(),
        Some(state.libraries()),
        &state.resources,
        &state.admin_health_probe_cache,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    serde_json::to_value(report).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
