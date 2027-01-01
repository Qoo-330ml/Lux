//! Lux Plugin UI Kit v1: a versioned, domain-neutral stylesheet and theme bridge that plugin UI
//! surfaces (`ui.panel` / `uiMounts`) load so they render with the exact Lux design language.
//!
//! The stylesheet is the verbatim Lux design tokens (`web/src/styles/01-tokens.css`, the single
//! source of truth for dark / light / accent presets) followed by the `lux-kit-*` component
//! layer in `assets/plugin-ui-kit/`. Both assets are embedded at compile time, contain no user
//! data, and are served publicly so public plugin pages can use them too.

use axum::http::{HeaderName, HeaderValue};

use super::*;

/// Public path of the plugin UI kit stylesheet.
pub(crate) const PLUGIN_UI_KIT_CSS_PATH: &str = "/api/v1/public/plugins/ui-kit/v1.css";
/// Public path of the plugin UI kit theme bridge script.
pub(crate) const PLUGIN_UI_KIT_JS_PATH: &str = "/api/v1/public/plugins/ui-kit/v1.js";

const PLUGIN_UI_KIT_CSS: &str = concat!(
    "/* Lux Plugin UI Kit v1. Tokens: web/src/styles/01-tokens.css. Components: assets/plugin-ui-kit/lux-ui-kit.css. */\n",
    include_str!("../../../web/src/styles/01-tokens.css"),
    "\n",
    include_str!("../../../assets/plugin-ui-kit/lux-ui-kit.css"),
);

const PLUGIN_UI_KIT_JS: &str = include_str!("../../../assets/plugin-ui-kit/lux-ui-kit.js");

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(PLUGIN_UI_KIT_CSS_PATH, get(plugin_ui_kit_css))
        .route(PLUGIN_UI_KIT_JS_PATH, get(plugin_ui_kit_js))
}

async fn plugin_ui_kit_css() -> Response {
    plugin_ui_kit_response("text/css; charset=utf-8", PLUGIN_UI_KIT_CSS)
}

async fn plugin_ui_kit_js() -> Response {
    plugin_ui_kit_response("text/javascript; charset=utf-8", PLUGIN_UI_KIT_JS)
}

fn plugin_ui_kit_response(content_type: &'static str, body: &'static str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    (StatusCode::OK, headers, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stylesheet_embeds_lux_tokens_before_components() {
        let tokens_at = PLUGIN_UI_KIT_CSS
            .find("html[data-lux-theme=\"light\"] {")
            .unwrap_or(usize::MAX);
        let accent_at = PLUGIN_UI_KIT_CSS
            .find("html[data-lux-accent=\"mint\"]")
            .unwrap_or(usize::MAX);
        let components_at = PLUGIN_UI_KIT_CSS
            .find(".lux-kit-page {")
            .unwrap_or(usize::MAX);
        assert!(PLUGIN_UI_KIT_CSS.contains("--lux-canvas-card: #1c1c1e;"));
        assert!(tokens_at < components_at);
        assert!(accent_at < components_at);
    }

    #[test]
    fn theme_bridge_exposes_versioned_global() {
        assert!(PLUGIN_UI_KIT_JS.contains("window.LuxUiKit"));
        assert!(PLUGIN_UI_KIT_JS.contains("data-lux-embedded"));
    }
}
