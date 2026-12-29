use serde::{Deserialize, Serialize};

/// Canonical media type for Discover chart entries.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "lowercase")]
pub enum DiscoverChartKind {
    Movie,
    Series,
}

impl DiscoverChartKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
        }
    }

    /// Matching `media_items.item_type` value in Lux's database.
    pub const fn lux_item_type(self) -> &'static str {
        match self {
            Self::Movie => "MOVIE",
            Self::Series => "SERIES",
        }
    }

    /// Matching `media_items.kind` value in embedded Hexgate subscriptions.
    pub const fn hexgate_kind(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "tv",
        }
    }
}

/// Public API DTO for one entry in a Discover chart list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverChartItem {
    pub id: String,
    pub tmdb_id: Option<i64>,
    pub kind: DiscoverChartKind,
    pub title: String,
    pub original_title: Option<String>,
    pub year: Option<i32>,
    pub rating: Option<f64>,
    pub votes: Option<i64>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub release_date: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub rank: u32,
    pub heat_score: Option<f64>,
    pub heat_label: Option<String>,
    pub platforms: Vec<String>,
    pub local_item_id: Option<String>,
    pub subscribed: bool,
    pub subscription_id: Option<i64>,
}

/// Public API DTO for a single Discover chart list (global or domestic platform).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverChartList {
    pub id: String,
    pub title: String,
    pub category: String,
    pub source: String,
    pub items: Vec<DiscoverChartItem>,
}

/// Public API response for `GET /api/v1/discover/charts` and `POST /api/v1/discover/charts/refresh`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverChartsResponse {
    pub lang: String,
    pub updated_at: String,
    pub stale: bool,
    pub tmdb_configured: bool,
    pub lists: Vec<DiscoverChartList>,
}

/// Internal persisted representation of a chart entry prior to per-user library/subscription
/// enrichment and local image proxy URL rewriting.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawChartItem {
    pub(crate) id: String,
    pub(crate) tmdb_id: Option<i64>,
    pub(crate) kind: DiscoverChartKind,
    pub(crate) title: String,
    pub(crate) original_title: Option<String>,
    pub(crate) year: Option<i32>,
    pub(crate) rating: Option<f64>,
    pub(crate) votes: Option<i64>,
    pub(crate) overview: Option<String>,
    pub(crate) genres: Vec<String>,
    pub(crate) release_date: Option<String>,
    /// Raw TMDb image path (e.g., `/abc123.jpg`).
    pub(crate) tmdb_poster_path: Option<String>,
    /// Raw TMDb backdrop path (e.g., `/xyz456.jpg`).
    pub(crate) tmdb_backdrop_path: Option<String>,
    /// Raw domestic CDN poster URL (used when `tmdb_poster_path` is absent).
    pub(crate) remote_poster_url: Option<String>,
    /// Referer header required by the domestic CDN when fetching `remote_poster_url`.
    pub(crate) remote_referer: Option<String>,
    pub(crate) rank: u32,
    pub(crate) heat_score: Option<f64>,
    pub(crate) heat_label: Option<String>,
    pub(crate) platforms: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawChartList {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) category: String,
    pub(crate) source: String,
    pub(crate) items: Vec<RawChartItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedChartsSnapshot {
    pub(crate) lang: String,
    pub(crate) updated_at_unix: i64,
    pub(crate) updated_at: String,
    pub(crate) lists: Vec<RawChartList>,
}
