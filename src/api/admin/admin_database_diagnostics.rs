use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/database-diagnostics",
            get(admin_database_diagnostics_status),
        )
        .route(
            "/api/v1/admin/database-diagnostics/run",
            post(admin_start_database_diagnostics),
        )
        .route(
            "/api/v1/admin/database-diagnostics/export",
            get(admin_export_database_diagnostics),
        )
}

pub(crate) async fn admin_database_diagnostics_status(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> Response {
    let diagnostics = state.database_diagnostics();
    let mut response = Json(diagnostics.status().await).into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    response
}

pub(crate) async fn admin_start_database_diagnostics(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let diagnostics = state.database_diagnostics();
    let status =
        diagnostics.request_collection().await.map_err(|error| {
            match error {
        crate::application::database_diagnostics::DatabaseDiagnosticsStartError::AlreadyRunning => {
            ApiError::conflict(&headers, "数据库体检正在运行")
        }
    }
        })?;
    let mut response = (StatusCode::ACCEPTED, Json(status)).into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    Ok(response)
}

pub(crate) async fn admin_export_database_diagnostics(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let diagnostics = state.database_diagnostics();
    let report = diagnostics
        .report()
        .await
        .ok_or_else(|| ApiError::conflict(&headers, "数据库体检报告尚未就绪"))?;
    Ok(database_diagnostics_export_response(report))
}

fn database_diagnostics_export_response(report: Value) -> Response {
    let mut response = Json(report).into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    response.headers_mut().insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"lux-database-diagnostics.json\""),
    );
    response
}

#[cfg(test)]
mod database_diagnostics_export_tests {
    use super::*;

    #[tokio::test]
    async fn report_export_is_a_no_store_json_attachment() {
        let response = database_diagnostics_export_response(json!({ "backend": "POSTGRESQL" }));

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store, max-age=0");
        assert_eq!(
            response.headers()[CONTENT_DISPOSITION],
            "attachment; filename=\"lux-database-diagnostics.json\""
        );
        let body = to_bytes(response.into_body(), 1024)
            .await
            .expect("JSON body");
        assert_eq!(body.as_ref(), br#"{"backend":"POSTGRESQL"}"#);
    }
}
