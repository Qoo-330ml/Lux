use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    sync::{OnceCell, RwLock},
    time::{Duration, sleep},
};

use crate::{
    application::provider_cache::{CacheLookup, ProviderResponseCache, cache_key, ttl_for_method},
    application::{
        plugin_protocol::{
            ImageCropSpec, METADATA_BUNDLE_CAPABILITY, METADATA_CREDITS_CAPABILITY,
            METADATA_EXTERNAL_IDS_CAPABILITY, METADATA_GET_CAPABILITY, METADATA_IMAGES_CAPABILITY,
            METADATA_SEARCH_CAPABILITY, METADATA_TRAILERS_CAPABILITY,
        },
        plugins::{PluginService, PluginServiceError},
    },
    library::LibraryScraperRole,
    observability::resources::ResourceMetrics,
    storage::{Database, StorageError, StoredLibraryScraper},
};

pub use crate::application::plugin_protocol::ImageCropSpec as ScraperImageCrop;

const SCRAPER_MAX_RETRIES: u32 = 2;
const SCRAPER_RETRY_DELAY: Duration = Duration::from_millis(300);
const SCRAPER_BACKOFF_BASE: Duration = Duration::from_millis(500);
const SCRAPER_BACKOFF_MAX: Duration = Duration::from_secs(12);
const MAX_HYDRATED_SEASON_EPISODES: usize = 500;

#[derive(Debug)]
struct ScraperUpstreamBackoff {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
}

/// Shared per-plugin rate-limit / upstream-timeout backoff coordinator across concurrent
/// [`ScraperPluginClient`] calls.
pub(crate) struct ScraperBackoffRegistry {
    entries: StdMutex<HashMap<String, ScraperUpstreamBackoff>>,
    jitter_counter: AtomicU64,
    base_delay: Duration,
    max_delay: Duration,
}

impl Default for ScraperBackoffRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ScraperBackoffRegistry {
    pub(crate) fn new() -> Self {
        Self::with_delays(SCRAPER_BACKOFF_BASE, SCRAPER_BACKOFF_MAX)
    }

    pub(crate) fn with_delays(base_delay: Duration, max_delay: Duration) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            jitter_counter: AtomicU64::new(1),
            base_delay,
            max_delay,
        }
    }

    fn lock_entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, ScraperUpstreamBackoff>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn pending_wait(&self, plugin_id: &str, now: Instant) -> Option<Duration> {
        let mut entries = self.lock_entries();
        let entry = entries.get_mut(plugin_id)?;
        let until = entry.cooldown_until?;
        if now >= until {
            entry.cooldown_until = None;
            return None;
        }
        Some(until.saturating_duration_since(now))
    }

    pub(crate) fn record_success(&self, plugin_id: &str) {
        self.lock_entries().remove(plugin_id);
    }

    pub(crate) fn record_upstream_backoff(
        &self,
        plugin_id: &str,
        now: Instant,
        retry_after: Option<Duration>,
    ) -> Duration {
        let nonce = self.jitter_counter.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.lock_entries();
        let entry = entries
            .entry(plugin_id.to_owned())
            .or_insert(ScraperUpstreamBackoff {
                consecutive_failures: 0,
                cooldown_until: None,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let shift = entry.consecutive_failures.saturating_sub(1).min(5);
        let multiplier = 1_u32.checked_shl(shift).unwrap_or(32);
        let exponential = self
            .base_delay
            .saturating_mul(multiplier)
            .min(self.max_delay);
        let delay = match retry_after {
            Some(hint) => hint.min(self.max_delay),
            None => jitter_delay(exponential, self.max_delay, nonce),
        };
        let until = now + delay;
        if entry.cooldown_until.is_none_or(|existing| until > existing) {
            entry.cooldown_until = Some(until);
        }
        delay
    }

    pub(crate) fn clear(&self, plugin_id: Option<&str>) {
        let mut entries = self.lock_entries();
        match plugin_id {
            Some(plugin_id) => {
                entries.remove(plugin_id);
            }
            None => entries.clear(),
        }
    }
}

fn jitter_delay(base: Duration, max_delay: Duration, nonce: u64) -> Duration {
    let mut mixed = nonce.wrapping_add(0x9e37_79b9_7f4a_7c15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^= mixed >> 31;
    let factor_permille = 800 + (mixed % 401);
    let millis = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let jittered_ms = millis.saturating_mul(factor_permille) / 1000;
    Duration::from_millis(jittered_ms.max(1)).min(max_delay)
}

fn parse_retry_after_hint(message: &str) -> Option<Duration> {
    let lower = message.to_ascii_lowercase();
    for marker in ["retry-after", "retry_after", "retry after"] {
        let Some(pos) = lower.find(marker) else {
            continue;
        };
        let rest = &lower[pos + marker.len()..];
        let trimmed = rest.trim_start_matches(|ch: char| {
            ch.is_ascii_whitespace() || matches!(ch, ':' | '=' | '"' | '\'')
        });
        let digits_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            continue;
        }
        if let Ok(seconds) = trimmed[..digits_len].parse::<u64>()
            && seconds > 0
        {
            return Some(Duration::from_secs(seconds).min(SCRAPER_BACKOFF_MAX));
        }
    }
    None
}

/// Stable item types understood by the scraper RPC contract.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub enum ScraperItemType {
    Movie,
    Series,
    Season,
    Episode,
    Person,
    BoxSet,
}

impl ScraperItemType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "Movie",
            Self::Series => "Series",
            Self::Season => "Season",
            Self::Episode => "Episode",
            Self::Person => "Person",
            Self::BoxSet => "BoxSet",
        }
    }
}

pub type ScraperFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Provider-neutral adapter contract used by application services.
///
/// Concrete providers own their endpoint models and implement this contract
/// in their adapter module. The application layer only sees the scraper
/// request/response models defined in this module.
pub trait ScraperAdapter: Send + Sync {
    fn provider_key(&self) -> &str;

    fn plugin_id(&self) -> Option<&str> {
        None
    }

    fn search(
        &self,
        request: ScraperSearchRequest,
    ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>>;

    fn get(
        &self,
        request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>>;

    fn bundle(
        &self,
        request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>>;

    fn images(
        &self,
        request: ScraperImageRequest,
    ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>>;

    fn credits(
        &self,
        request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>>;

    fn external_ids(
        &self,
        request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>>;

    fn trailers(
        &self,
        request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>>;

    fn with_resource_metrics(&self, _resources: ResourceMetrics) {}

    fn clear_response_cache(&self) -> ScraperFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    fn flush_response_cache(&self) -> ScraperFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct UnconfiguredScraper;

impl UnconfiguredScraper {
    fn unavailable<T: Send + 'static>(
        method: &'static str,
    ) -> ScraperFuture<'static, Result<T, ScraperError>> {
        Box::pin(std::future::ready(Err(
            ScraperError::UnsupportedCapability(method.to_owned()),
        )))
    }
}

impl ScraperAdapter for UnconfiguredScraper {
    fn provider_key(&self) -> &str {
        ""
    }

    fn search(
        &self,
        _request: ScraperSearchRequest,
    ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
        Self::unavailable(METADATA_SEARCH_CAPABILITY)
    }

    fn get(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
        Self::unavailable(METADATA_GET_CAPABILITY)
    }

    fn bundle(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
        Self::unavailable(METADATA_BUNDLE_CAPABILITY)
    }

    fn images(
        &self,
        _request: ScraperImageRequest,
    ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
        Self::unavailable(METADATA_IMAGES_CAPABILITY)
    }

    fn credits(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
        Self::unavailable(METADATA_CREDITS_CAPABILITY)
    }

    fn external_ids(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
        Self::unavailable(METADATA_EXTERNAL_IDS_CAPABILITY)
    }

    fn trailers(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
        Self::unavailable(METADATA_TRAILERS_CAPABILITY)
    }
}

/// Provider-neutral handle shared by metadata application services.
#[derive(Clone)]
pub enum ScraperProvider {
    Adapter(Arc<dyn ScraperAdapter>),
    Generic(Box<ScraperPluginClient>),
}

impl ScraperProvider {
    pub fn unconfigured() -> Self {
        Self::from_adapter(UnconfiguredScraper)
    }

    pub fn from_adapter<A>(adapter: A) -> Self
    where
        A: ScraperAdapter + 'static,
    {
        Self::Adapter(Arc::new(adapter))
    }

    pub fn from_scraper(client: ScraperPluginClient) -> Self {
        Self::Generic(Box::new(client))
    }

    pub fn plugin_id(&self) -> Option<&str> {
        match self {
            Self::Adapter(adapter) => adapter.plugin_id(),
            Self::Generic(client) => Some(client.plugin_id()),
        }
    }

    pub fn provider_key(&self) -> &str {
        match self {
            Self::Adapter(adapter) => adapter.provider_key(),
            Self::Generic(client) => client.provider_key(),
        }
    }

    pub fn matches_scraper_id(&self, selected_scraper: &str) -> bool {
        match self {
            Self::Adapter(adapter) => scraper_id_matches_provider(
                selected_scraper,
                adapter.plugin_id(),
                adapter.provider_key(),
                &[],
            ),
            Self::Generic(client) => client.matches_scraper_id(selected_scraper),
        }
    }

    pub fn supports_item_type(&self, item_type: &str) -> bool {
        match self {
            Self::Adapter(_) => true,
            Self::Generic(client) => client.supports_item_type(item_type),
        }
    }

    pub(crate) fn with_resource_metrics(self, resources: ResourceMetrics) -> Self {
        match self {
            Self::Adapter(adapter) => {
                adapter.with_resource_metrics(resources);
                Self::Adapter(adapter)
            }
            Self::Generic(client) => {
                Self::Generic(Box::new((*client).with_resource_metrics(resources)))
            }
        }
    }

    pub fn selected_provider_entry<'a>(
        &self,
        result: &'a ScraperSearchResult,
    ) -> Option<(&'a str, &'a str)> {
        result.selected_provider_entry(self.provider_key())
    }

    pub async fn search_generic(
        &self,
        request: ScraperSearchRequest,
    ) -> Result<ScraperSearchResponse, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.search(request).await,
            Self::Generic(client) => client.search(request).await,
        }
    }

    pub async fn get_generic(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperMetadata, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.get(request).await,
            Self::Generic(client) => client.get(request).await,
        }
    }

    pub async fn bundle_generic(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperMetadataBundle, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.bundle(request).await,
            Self::Generic(client) => client.bundle(request).await,
        }
    }

    pub async fn images_generic(
        &self,
        request: ScraperImageRequest,
    ) -> Result<ScraperImagesResponse, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.images(request).await,
            Self::Generic(client) => client.images(request).await,
        }
    }

    pub async fn credits_generic(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperCreditsResponse, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.credits(request).await,
            Self::Generic(client) => client.credits(request).await,
        }
    }

    pub async fn external_ids_generic(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperExternalIdsResponse, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.external_ids(request).await,
            Self::Generic(client) => client.external_ids(request).await,
        }
    }

    pub async fn trailers_generic(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperTrailersResponse, ScraperError> {
        match self {
            Self::Adapter(adapter) => adapter.trailers(request).await,
            Self::Generic(client) => client.trailers(request).await,
        }
    }

    pub(crate) async fn clear_response_cache(&self) {
        match self {
            Self::Adapter(adapter) => adapter.clear_response_cache().await,
            Self::Generic(client) => client.clear_response_cache().await,
        }
    }

    pub(crate) async fn flush_response_cache(&self) {
        match self {
            Self::Adapter(adapter) => adapter.flush_response_cache().await,
            Self::Generic(client) => client.flush_response_cache().await,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScraperSearchRequest {
    pub item_type: ScraperItemType,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    pub language: String,
}

impl ScraperSearchRequest {
    pub fn new(
        item_type: ScraperItemType,
        name: impl Into<String>,
        year: Option<i32>,
        language: impl Into<String>,
    ) -> Self {
        Self {
            item_type,
            name: name.into(),
            raw_name: None,
            year,
            language: language.into(),
        }
    }

    pub fn with_raw_name(mut self, raw_name: Option<String>) -> Self {
        self.raw_name = raw_name.filter(|value| !value.trim().is_empty());
        self
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScraperGetRequest {
    pub item_type: ScraperItemType,
    pub provider_id: String,
    pub language: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<i32>,
}

impl ScraperGetRequest {
    pub fn new(
        item_type: ScraperItemType,
        provider_id: impl Into<String>,
        language: impl Into<String>,
    ) -> Self {
        Self {
            item_type,
            provider_id: provider_id.into(),
            language: language.into(),
            season_number: None,
            episode_number: None,
        }
    }

    pub fn for_season(
        provider_id: impl Into<String>,
        season_number: i32,
        language: impl Into<String>,
    ) -> Self {
        Self {
            item_type: ScraperItemType::Season,
            provider_id: provider_id.into(),
            language: language.into(),
            season_number: Some(season_number),
            episode_number: None,
        }
    }

    pub fn for_episode(
        provider_id: impl Into<String>,
        season_number: i32,
        episode_number: i32,
        language: impl Into<String>,
    ) -> Self {
        Self {
            item_type: ScraperItemType::Episode,
            provider_id: provider_id.into(),
            language: language.into(),
            season_number: Some(season_number),
            episode_number: Some(episode_number),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScraperImageRequest {
    pub item_type: ScraperItemType,
    pub provider_id: String,
    pub language: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<i32>,
}

impl ScraperImageRequest {
    pub fn new(
        item_type: ScraperItemType,
        provider_id: impl Into<String>,
        language: impl Into<String>,
    ) -> Self {
        Self {
            item_type,
            provider_id: provider_id.into(),
            language: language.into(),
            original_language: None,
            season_number: None,
            episode_number: None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScraperSearchResponse {
    #[serde(default)]
    pub items: Vec<ScraperSearchResult>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScraperSearchResult {
    #[serde(rename = "Type", alias = "type", default)]
    pub item_type: Option<String>,
    #[serde(rename = "Name", alias = "name", default)]
    pub title: Option<String>,
    #[serde(rename = "OriginalTitle", alias = "originalTitle", default)]
    pub original_title: Option<String>,
    #[serde(rename = "Overview", alias = "overview", default)]
    pub overview: Option<String>,
    #[serde(rename = "ProductionYear", alias = "productionYear", default)]
    pub production_year: Option<i32>,
    #[serde(
        rename = "Rating",
        alias = "rating",
        alias = "VoteAverage",
        alias = "voteAverage",
        default
    )]
    pub rating: Option<f64>,
    #[serde(rename = "PremiereDate", alias = "premiereDate", default)]
    pub premiere_date: Option<String>,
    #[serde(rename = "OriginalLanguage", alias = "originalLanguage", default)]
    pub original_language: Option<String>,
    #[serde(rename = "ProviderIds", alias = "providerIds", default)]
    pub provider_ids: BTreeMap<String, String>,
    #[serde(rename = "SearchProviderName", alias = "searchProviderName", default)]
    pub provider_name: Option<String>,
    #[serde(rename = "ImageUrl", alias = "imageUrl", default)]
    pub image_url: Option<String>,
    #[serde(rename = "BackdropImageUrl", alias = "backdropImageUrl", default)]
    pub backdrop_image_url: Option<String>,
    /// Optional provider hint that this result matched an unambiguous, unique identifier
    /// (e.g. product code / ISBN / catalog number) directly extracted from the query.
    #[serde(rename = "ExactMatch", alias = "exactMatch", default)]
    pub exact_match: bool,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::{
        PluginServiceError, ScraperError, ScraperFailureCause, ScraperPluginClient,
        ScraperResolver, ScraperSearchResult, declares_metadata_search, decode_bundle_response,
        decode_bundle_response_ref, decode_credits_response, decode_credits_response_ref,
        decode_images_response, decode_images_response_ref, decode_metadata_response,
        decode_metadata_response_ref, decode_search_response, decode_search_response_ref,
        deserialize_value_ref, metadata_capability_for_method, provider_id_for_key,
        provider_key_from_plugin_id, retryable_scraper_error, scraper_id_matches_provider,
    };
    use crate::application::plugin_runtime::PluginRuntimeError;
    use crate::{application::plugins::PluginService, config::Config, storage::Database};
    use serde_json::json;
    use tokio::sync::OnceCell;

    #[test]
    fn scraper_failure_cause_names_the_real_reason_without_plugin_text() {
        let reported = |code: &str| {
            ScraperError::Plugin(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                code: code.to_owned(),
                message: "https://api.example/3/search?api_key=secret".to_owned(),
            }))
        };
        let cases = vec![
            (
                ScraperError::Provider("upstream failed".to_owned()),
                ScraperFailureCause::ProviderFailed,
                "PROVIDER_ERROR",
            ),
            (
                ScraperError::UnsupportedCapability("metadata.search".to_owned()),
                ScraperFailureCause::UnsupportedCapability,
                "UNSUPPORTED_CAPABILITY",
            ),
            (
                ScraperError::InvalidResponse("bad body".to_owned()),
                ScraperFailureCause::InvalidResponse,
                "SCRAPER_INVALID_RESPONSE",
            ),
            (
                ScraperError::Plugin(PluginServiceError::UnknownPlugin("org.lux.tmdb".to_owned())),
                ScraperFailureCause::PluginNotInstalled,
                "PLUGIN_UNKNOWN",
            ),
            (
                ScraperError::Plugin(PluginServiceError::Unavailable("org.lux.tmdb".to_owned())),
                ScraperFailureCause::PluginDisabled,
                "PLUGIN_UNAVAILABLE",
            ),
            (
                ScraperError::Plugin(PluginServiceError::InvalidConfig),
                ScraperFailureCause::PluginConfigInvalid,
                "PLUGIN_CONFIG_INVALID",
            ),
            (
                ScraperError::Plugin(PluginServiceError::Unsupported("metadata.search")),
                ScraperFailureCause::PluginUnsupported,
                "PLUGIN_UNSUPPORTED",
            ),
            (
                ScraperError::Plugin(PluginServiceError::Runtime(PluginRuntimeError::Timeout)),
                ScraperFailureCause::PluginTimeout,
                "PLUGIN_TIMEOUT",
            ),
            (
                ScraperError::Plugin(PluginServiceError::Runtime(PluginRuntimeError::Exited)),
                ScraperFailureCause::PluginExited,
                "PLUGIN_EXITED",
            ),
            (
                ScraperError::Plugin(PluginServiceError::Runtime(PluginRuntimeError::Io(
                    std::io::Error::other("spawn denied"),
                ))),
                ScraperFailureCause::PluginStartFailed,
                "PLUGIN_IO_FAILED",
            ),
            (
                reported("PLUGIN_TIMEOUT"),
                ScraperFailureCause::UpstreamTimeout,
                "PLUGIN_REPORTED_TIMEOUT",
            ),
            (
                reported("PLUGIN_UNAVAILABLE"),
                ScraperFailureCause::UpstreamUnavailable,
                "PLUGIN_REPORTED_UNAVAILABLE",
            ),
            (
                reported("PLUGIN_RATE_LIMITED"),
                ScraperFailureCause::UpstreamRateLimited,
                "PLUGIN_REPORTED_RATE_LIMITED",
            ),
            (
                reported("PLUGIN_AUTH_FAILED"),
                ScraperFailureCause::UpstreamAuthFailed,
                "PLUGIN_REPORTED_AUTH_FAILED",
            ),
            (
                reported("PLUGIN_PROVIDER_NOT_FOUND"),
                ScraperFailureCause::UpstreamNotFound,
                "PLUGIN_REPORTED_NOT_FOUND",
            ),
            (
                reported("PLUGIN_INVALID_RESPONSE"),
                ScraperFailureCause::UpstreamInvalidResponse,
                "PLUGIN_REPORTED_INVALID_RESPONSE",
            ),
            (
                reported("PLUGIN_INTERNAL_ERROR"),
                ScraperFailureCause::PluginInternal,
                "PLUGIN_REPORTED_INTERNAL_ERROR",
            ),
            (
                reported("PLUGIN_SOMETHING_NEW"),
                ScraperFailureCause::PluginReportedUnknown,
                "PLUGIN_REPORTED_ERROR",
            ),
        ];

        for (error, expected, expected_code) in cases {
            let cause = ScraperFailureCause::from_error(&error);
            assert_eq!(cause, expected, "{error}");
            assert_eq!(cause.as_str(), expected_code);
            // Only the stable host code is exposed; the plugin message (with an upstream URL and a
            // key) must never reach a response body or a log field.
            assert!(!cause.as_str().contains("api.example"));
            assert!(!cause.as_str().contains("api_key"));
        }
    }

    #[test]
    fn selects_the_id_for_the_configured_scraper() {
        let result = ScraperSearchResult {
            provider_ids: BTreeMap::from([
                ("Imdb".to_owned(), "tt123".to_owned()),
                ("Tvdb".to_owned(), "456".to_owned()),
            ]),
            ..ScraperSearchResult::default()
        };

        assert_eq!(
            result.selected_provider_entry("tvdb"),
            Some(("Tvdb", "456")),
        );
        assert_eq!(
            result.selected_provider_entry("org.example.tvdb"),
            Some(("Tvdb", "456")),
        );
        assert_eq!(result.selected_provider_entry("tmdb"), None);

        let only_other_provider = ScraperSearchResult {
            provider_ids: BTreeMap::from([("Imdb".to_owned(), "tt123".to_owned())]),
            ..ScraperSearchResult::default()
        };
        assert_eq!(only_other_provider.selected_provider_entry("tmdb"), None);
    }

    #[test]
    fn derives_legacy_provider_key_from_plugin_id() {
        assert_eq!(provider_key_from_plugin_id("org.lux.imdb"), "imdb");
        assert_eq!(provider_key_from_plugin_id("org.example.douban"), "douban");
        assert_eq!(provider_key_from_plugin_id("tmdb"), "tmdb");
    }

    #[test]
    fn selects_the_id_for_the_active_provider_namespace() {
        let provider_ids = BTreeMap::from([
            ("Tmdb".to_owned(), "123".to_owned()),
            ("Imdb".to_owned(), "tt1234567".to_owned()),
            ("Douban".to_owned(), "douban-456".to_owned()),
        ]);

        assert_eq!(
            provider_id_for_key(&provider_ids, "imdb"),
            Some("tt1234567")
        );
        assert_eq!(
            provider_id_for_key(&provider_ids, "org.example.douban"),
            Some("douban-456")
        );
        assert_eq!(provider_id_for_key(&provider_ids, "tvdb"), None);
    }

    #[tokio::test]
    async fn unconfigured_provider_never_attempts_an_external_call() {
        let provider = super::ScraperProvider::unconfigured();
        let result = provider
            .search_generic(super::ScraperSearchRequest::new(
                super::ScraperItemType::Movie,
                "Example",
                None,
                "zh-CN",
            ))
            .await;

        assert!(matches!(
            result,
            Err(super::ScraperError::UnsupportedCapability(capability))
                if capability == super::METADATA_SEARCH_CAPABILITY
        ));
    }

    #[test]
    fn decodes_metadata_bundle_with_attached_provider_data() {
        let bundle = decode_bundle_response(json!({
            "metadata": {"Name": "Example", "ProviderIds": {"Tmdb": "7"}},
            "images": {"images": [{"Type": "Primary", "Url": "https://image.example/poster.jpg"}]},
            "credits": {"cast": [{"Id": "9", "Name": "演员甲"}], "crew": []},
            "externalIds": {"providerIds": {"Tmdb": "7", "Imdb": "tt7"}},
            "trailers": {"trailers": []}
        }))
        .expect("valid metadata bundle");

        assert_eq!(bundle.metadata.title.as_deref(), Some("Example"));
        assert_eq!(bundle.images.images.len(), 1);
        assert_eq!(bundle.credits.cast[0].provider_id, "9");
        assert_eq!(bundle.external_ids.provider_ids["Imdb"], "tt7");
    }

    #[test]
    fn borrowed_scraper_decoders_match_owned_decoders_without_consuming_cached_values() {
        let search_value = json!({
            "items": [{
                "Type": "Movie",
                "Name": "Example",
                "ProviderIds": {"Tmdb": "7"}
            }]
        });
        assert_eq!(
            decode_search_response_ref(&search_value).expect("borrowed search response"),
            decode_search_response(search_value.clone()).expect("owned search response")
        );
        assert_eq!(search_value["items"][0]["Name"], "Example");

        let metadata_value = json!({"metadata": {"Name": "Example", "ProviderIds": {"Tmdb": "7"}}});
        assert_eq!(
            decode_metadata_response_ref(&metadata_value).expect("borrowed metadata response"),
            decode_metadata_response(metadata_value.clone()).expect("owned metadata response")
        );
        assert_eq!(metadata_value["metadata"]["Name"], "Example");

        let images_value = json!({
            "images": [{"Type": "Primary", "Url": "https://image.example/poster.jpg"}],
            "originalLanguageMode": true
        });
        assert_eq!(
            decode_images_response_ref(&images_value).expect("borrowed image response"),
            decode_images_response(images_value.clone()).expect("owned image response")
        );
        assert_eq!(
            images_value["images"][0]["Url"],
            "https://image.example/poster.jpg"
        );

        let credits_value = json!({"cast": [{"Id": "person-7", "Name": "Actor"}], "crew": []});
        assert_eq!(
            decode_credits_response_ref(&credits_value).expect("borrowed credits response"),
            decode_credits_response(credits_value.clone()).expect("owned credits response")
        );
        assert_eq!(credits_value["cast"][0]["Id"], "person-7");

        let external_ids_value = json!({"ProviderIds": {"Imdb": "tt7"}});
        assert_eq!(
            deserialize_value_ref::<super::ScraperExternalIdsResponse>(&external_ids_value)
                .expect("borrowed external IDs response"),
            serde_json::from_value(external_ids_value.clone())
                .expect("owned external IDs response")
        );
        assert_eq!(external_ids_value["ProviderIds"]["Imdb"], "tt7");

        let trailers_value =
            json!({"trailers": [{"Name": "Trailer", "Url": "https://video.example/trailer"}]});
        assert_eq!(
            deserialize_value_ref::<super::ScraperTrailersResponse>(&trailers_value)
                .expect("borrowed trailers response"),
            serde_json::from_value(trailers_value.clone()).expect("owned trailers response")
        );
        assert_eq!(trailers_value["trailers"][0]["Name"], "Trailer");

        let bundle_value = json!({
            "metadata": {"Name": "Example", "ProviderIds": {"Tmdb": "7"}},
            "images": {"images": []},
            "credits": {"cast": [], "crew": []},
            "externalIds": {"ProviderIds": {"Imdb": "tt7"}},
            "trailers": {"trailers": []}
        });
        assert_eq!(
            decode_bundle_response_ref(&bundle_value).expect("borrowed bundle response"),
            decode_bundle_response(bundle_value.clone()).expect("owned bundle response")
        );
        assert_eq!(bundle_value["metadata"]["Name"], "Example");
    }

    #[tokio::test]
    async fn unconfigured_scraper_resolution_reads_one_configuration_per_item()
    -> Result<(), Box<dyn std::error::Error>> {
        const ITEM_COUNT: usize = 205;
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Unconfigured", crate::library::LibraryKind::Movie, false)
            .await?;
        let item_ids = (0..ITEM_COUNT)
            .map(|index| format!("unconfigured-item-{index:03}"))
            .collect::<Vec<_>>();
        for item_id in &item_ids {
            sqlx::query(
                "INSERT INTO media_items
                    (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }
        let plugins = PluginService::new(database.clone(), config.config_dir);
        let resolver = ScraperResolver::new(database.clone(), plugins);

        database.reset_query_count();
        for item_id in &item_ids {
            assert!(resolver.for_item_ordered(item_id).await?.is_empty());
        }
        assert!((ITEM_COUNT..=ITEM_COUNT + 1).contains(&database.query_count()));

        database.reset_query_count();
        let available = resolver.has_selected_scrapers_for_items(&item_ids).await?;
        assert_eq!(available.len(), ITEM_COUNT);
        assert!(
            available
                .values()
                .all(|available| matches!(available, Ok(false)))
        );
        assert!((1..=2).contains(&database.query_count()));

        Ok(())
    }

    #[tokio::test]
    async fn scraper_client_cache_revalidates_after_config_revision_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let resolver = ScraperResolver::new(database, plugins.clone());
        let revision = plugins.scraper_client_revision();
        let cached_client = ScraperPluginClient::new_with_provider_key_and_capabilities(
            plugins.clone(),
            "missing-plugin",
            "missing-provider",
            Vec::new(),
            Some(Vec::new()),
            plugins.provider_cache(),
        );
        let client_cell = Arc::new(OnceCell::new());
        assert!(client_cell.set(cached_client).is_ok());
        {
            let mut cache = resolver.client_cache.write().await;
            cache.revision = revision;
            cache
                .clients
                .insert("missing-plugin".to_owned(), client_cell);
        }

        let cached = resolver
            .client_for_scraper("missing-plugin")
            .await
            .expect("same-revision client should be reused");
        assert_eq!(cached.plugin_id(), "missing-plugin");

        // Cache hits must stay on the shared read lock and never block behind another reader.
        {
            let _read_guard = resolver.client_cache.read().await;
            let hit = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                resolver.client_for_scraper("missing-plugin"),
            )
            .await
            .expect("cache hit must not block on write lock while a read guard is held")
            .expect("cached client should still be returned");
            assert_eq!(hit.plugin_id(), "missing-plugin");
        }

        plugins.invalidate_scraper_client_cache();
        assert_ne!(revision, plugins.scraper_client_revision());
        assert!(matches!(
            resolver.client_for_scraper("missing-plugin").await,
            Err(ScraperError::Plugin(PluginServiceError::UnknownPlugin(_)))
        ));
        Ok(())
    }

    #[test]
    fn scraper_retries_only_plugin_process_failures() {
        assert!(retryable_scraper_error(&ScraperError::Plugin(
            PluginServiceError::Runtime(PluginRuntimeError::Timeout),
        )));
        assert!(retryable_scraper_error(&ScraperError::Plugin(
            PluginServiceError::Runtime(PluginRuntimeError::Exited),
        )));
        assert!(retryable_scraper_error(&ScraperError::Plugin(
            PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                code: "PLUGIN_RATE_LIMITED".to_owned(),
                message: "429 Retry-After: 2".to_owned(),
            }),
        )));
        assert!(retryable_scraper_error(&ScraperError::Plugin(
            PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                code: "PLUGIN_TIMEOUT".to_owned(),
                message: "upstream timed out".to_owned(),
            }),
        )));
        for fail_fast_code in [
            "PLUGIN_AUTH_FAILED",
            "PLUGIN_PROVIDER_NOT_FOUND",
            "PLUGIN_INVALID_CONFIG",
            "PLUGIN_NOT_SUPPORTED",
        ] {
            assert!(
                !retryable_scraper_error(&ScraperError::Plugin(PluginServiceError::Runtime(
                    PluginRuntimeError::Plugin {
                        code: fail_fast_code.to_owned(),
                        message: "permanent failure".to_owned(),
                    },
                ))),
                "{fail_fast_code} must fail fast without retries"
            );
        }
        assert!(!retryable_scraper_error(&ScraperError::Provider(
            "rate limited".to_owned(),
        )));
        assert!(!retryable_scraper_error(&ScraperError::InvalidResponse(
            "invalid payload".to_owned(),
        )));
    }

    #[test]
    fn scraper_backoff_registry_coordinates_429_jitter_retry_after_and_success_reset() {
        let registry = super::ScraperBackoffRegistry::with_delays(
            std::time::Duration::from_millis(100),
            std::time::Duration::from_secs(5),
        );
        let now = std::time::Instant::now();
        assert_eq!(registry.pending_wait("org.lux.tmdb", now), None);

        let first = registry.record_upstream_backoff("org.lux.tmdb", now, None);
        assert!(first >= std::time::Duration::from_millis(80));
        assert!(first <= std::time::Duration::from_millis(120));
        assert!(registry.pending_wait("org.lux.tmdb", now).is_some());
        assert_eq!(registry.pending_wait("org.lux.douban", now), None);

        // Retry-After hint is respected and capped at max_delay.
        let hinted = registry.record_upstream_backoff(
            "org.lux.tmdb",
            now,
            super::parse_retry_after_hint("429 Too Many Requests; Retry-After: 3"),
        );
        assert_eq!(hinted, std::time::Duration::from_secs(3));
        let capped = registry.record_upstream_backoff(
            "org.lux.tmdb",
            now,
            super::parse_retry_after_hint("retry_after=999"),
        );
        assert_eq!(capped, std::time::Duration::from_secs(5));

        registry.record_success("org.lux.tmdb");
        assert_eq!(registry.pending_wait("org.lux.tmdb", now), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scraper_client_retries_rate_limited_and_fails_fast_on_auth_failed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        const PLUGIN_ID: &str = "org.lux.test-scraper-backoff";
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        let binaries_dir = plugin_dir.join("binaries");
        tokio::fs::create_dir_all(&binaries_dir).await?;
        let call_log = root.path().join("calls.log");
        let entrypoint = binaries_dir.join("plugin");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.shutdown"'*)
      printf '{"id":"%s","result":{}}\n' "$id"
      exit 0
      ;;
  esac
  printf '%s\n' "$line" >> "__CALL_LOG__"
  case "$line" in
    *'"providerId":"auth-fail"'*)
      printf '{"id":"%s","error":{"code":"PLUGIN_AUTH_FAILED","message":"bad key"}}\n' "$id"
      ;;
    *'"providerId":"rate-limit"'*)
      count=$(grep -c '"rate-limit"' "__CALL_LOG__")
      if [ "$count" -eq 1 ]; then
        printf '{"id":"%s","error":{"code":"PLUGIN_RATE_LIMITED","message":"429 too many requests"}}\n' "$id"
      else
        printf '{"id":"%s","result":{"metadata":{"Name":"Recovered Movie","ProviderIds":{"Tmdb":"rate-limit"}}}}\n' "$id"
      fi
      ;;
    *)
      printf '{"id":"%s","result":{"metadata":{"Name":"Other","ProviderIds":{"Tmdb":"other"}}}}\n' "$id"
      ;;
  esac
done
"#
        .replace(
            "__CALL_LOG__",
            call_log.to_str().ok_or("utf8 call log path")?,
        );
        tokio::fs::write(&entrypoint, script).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test Scraper Backoff",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "providerKey": "tmdb",
                "capabilities": ["metadata.search", "metadata.get"],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        plugins.install(PLUGIN_ID).await?;

        let shared_backoff = Arc::new(super::ScraperBackoffRegistry::with_delays(
            std::time::Duration::from_millis(40),
            std::time::Duration::from_millis(200),
        ));
        let client = plugins
            .scraper_client(PLUGIN_ID)
            .await?
            .with_backoff_registry(Arc::clone(&shared_backoff));

        // 1) PLUGIN_RATE_LIMITED triggers per-plugin backoff and succeeds on bounded retry.
        let recovered = client
            .get(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "rate-limit",
                "zh-CN",
            ))
            .await?;
        assert_eq!(recovered.title.as_deref(), Some("Recovered Movie"));
        let log_after_rate_limit = tokio::fs::read_to_string(&call_log).await?;
        assert_eq!(
            log_after_rate_limit
                .lines()
                .filter(|line| line.contains("\"rate-limit\""))
                .count(),
            2,
            "rate-limited request should retry once and succeed"
        );
        assert_eq!(
            shared_backoff.pending_wait(PLUGIN_ID, std::time::Instant::now()),
            None,
            "successful retry must clear plugin backoff"
        );

        // 2) Sibling client sharing the same registry waits out an active plugin cooldown before
        // dispatching to the plugin.
        shared_backoff.record_upstream_backoff(
            PLUGIN_ID,
            std::time::Instant::now(),
            Some(std::time::Duration::from_millis(80)),
        );
        let sibling_client = plugins
            .scraper_client(PLUGIN_ID)
            .await?
            .with_backoff_registry(Arc::clone(&shared_backoff));
        let started = std::time::Instant::now();
        let other = sibling_client
            .get(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "other",
                "zh-CN",
            ))
            .await?;
        assert_eq!(other.title.as_deref(), Some("Other"));
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(60),
            "sibling client must honor shared plugin cooldown before dispatching"
        );

        // 3) PLUGIN_AUTH_FAILED fails fast with zero retries and does not set backoff.
        let auth_error = client
            .get(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "auth-fail",
                "zh-CN",
            ))
            .await
            .expect_err("auth failure should error");
        assert_eq!(
            ScraperFailureCause::from_error(&auth_error),
            ScraperFailureCause::UpstreamAuthFailed
        );
        let log_after_auth = tokio::fs::read_to_string(&call_log).await?;
        assert_eq!(
            log_after_auth
                .lines()
                .filter(|line| line.contains("\"auth-fail\""))
                .count(),
            1,
            "PLUGIN_AUTH_FAILED must fail fast with 0 retries"
        );
        assert_eq!(
            shared_backoff.pending_wait(PLUGIN_ID, std::time::Instant::now()),
            None
        );

        plugins.stop_all().await;
        database.close().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn season_get_hydrates_episode_provider_response_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        const PLUGIN_ID: &str = "org.lux.test-season-hydrate";
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        let binaries_dir = plugin_dir.join("binaries");
        tokio::fs::create_dir_all(&binaries_dir).await?;
        let call_log = root.path().join("season-calls.log");
        let entrypoint = binaries_dir.join("plugin");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.shutdown"'*)
      printf '{"id":"%s","result":{}}\n' "$id"
      exit 0
      ;;
  esac
  printf '%s\n' "$line" >> "__CALL_LOG__"
  printf '{"id":"%s","result":{"metadata":{"Type":"Season","Name":"第 1 季","ProviderIds":{"Tmdb":"s1"},"Items":[{"Type":"Episode","EpisodeNumber":1,"Name":"第 1 集","Overview":"首播剧情","ProviderIds":{"Tmdb":"ep1"}},{"Type":"Episode","EpisodeNumber":2,"Name":"第 2 集","PremiereDate":"2023-01-16","ProviderIds":{"Tmdb":"ep2"}}]}}}' "$id"
  printf '\n'
done
"#
        .replace(
            "__CALL_LOG__",
            call_log.to_str().ok_or("utf8 call log path")?,
        );
        tokio::fs::write(&entrypoint, script).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test Season Hydrate",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "providerKey": "tmdb",
                "capabilities": ["metadata.search", "metadata.get"],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        plugins.install(PLUGIN_ID).await?;
        let client = plugins.scraper_client(PLUGIN_ID).await?;

        let season = client
            .get(super::ScraperGetRequest::for_season("207468", 1, "zh-CN"))
            .await?;
        assert_eq!(season.title.as_deref(), Some("第 1 季"));

        let ep1 = client
            .get(super::ScraperGetRequest::for_episode(
                "207468", 1, 1, "zh-CN",
            ))
            .await?;
        let ep2 = client
            .get(super::ScraperGetRequest::for_episode(
                "207468", 1, 2, "zh-CN",
            ))
            .await?;
        assert_eq!(ep1.title.as_deref(), Some("第 1 集"));
        assert_eq!(ep1.overview.as_deref(), Some("首播剧情"));
        assert_eq!(ep1.provider_id("tmdb"), Some("ep1"));
        assert_eq!(ep2.title.as_deref(), Some("第 2 集"));
        assert_eq!(ep2.premiere_date.as_deref(), Some("2023-01-16"));

        let calls = tokio::fs::read_to_string(&call_log).await?.lines().count();
        assert_eq!(
            calls, 1,
            "episode gets should be served from the season-hydrated response cache"
        );

        plugins.stop_all().await;
        database.close().await;
        Ok(())
    }

    #[test]
    fn metadata_methods_map_to_declared_capabilities() {
        assert_eq!(
            metadata_capability_for_method("metadata.search"),
            Some("metadata.search")
        );
        assert_eq!(
            metadata_capability_for_method("metadata.externalIds"),
            Some("metadata.externalIds")
        );
        assert_eq!(metadata_capability_for_method("chapters.lookup"), None);
    }

    #[test]
    fn only_a_plugin_declaring_metadata_search_is_a_scraper() {
        assert!(declares_metadata_search(&["metadata.search".to_owned()]));
        assert!(declares_metadata_search(&["METADATA.SEARCH".to_owned()]));
        assert!(declares_metadata_search(&[
            "ratings.batch".to_owned(),
            "metadata.search".to_owned()
        ]));
        // The Trakt ratings plugin: a usable plugin, but not a metadata source.
        assert!(!declares_metadata_search(&[
            "ratings.lookup".to_owned(),
            "ratings.batch".to_owned(),
            "ratings.search".to_owned(),
        ]));
        assert!(!declares_metadata_search(&["metadata.images".to_owned()]));
        assert!(!declares_metadata_search(&[]));
    }

    #[test]
    fn unsupported_metadata_capability_has_stable_error_text() {
        let error = ScraperError::UnsupportedCapability("metadata.images".to_owned());
        assert_eq!(
            error.to_string(),
            "scraper capability unavailable: metadata.images"
        );
    }

    #[test]
    fn scraper_id_matching_accepts_provider_aliases_and_plugin_id() {
        assert!(scraper_id_matches_provider(
            "tmdb",
            Some("org.lux.tmdb"),
            "tmdb",
            &["tmdb".to_owned()]
        ));
        assert!(scraper_id_matches_provider(
            "legacy-tmdb",
            Some("org.lux.tmdb"),
            "tmdb",
            &["legacy-tmdb".to_owned()]
        ));
        assert!(scraper_id_matches_provider(
            "org.lux.tmdb",
            Some("org.lux.tmdb"),
            "tmdb",
            &[]
        ));
        assert!(!scraper_id_matches_provider(
            "douban",
            Some("org.lux.tmdb"),
            "tmdb",
            &["tmdb".to_owned()]
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cached_bundle_serves_single_capability_calls_without_extra_plugin_rpcs()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        const PLUGIN_ID: &str = "org.lux.test-bundle-reuse";
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        let binaries_dir = plugin_dir.join("binaries");
        tokio::fs::create_dir_all(&binaries_dir).await?;
        let call_log = root.path().join("bundle-calls.log");
        let entrypoint = binaries_dir.join("plugin");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.shutdown"'*)
      printf '{"id":"%s","result":{}}\n' "$id"
      exit 0
      ;;
  esac
  printf '%s\n' "$line" >> "__CALL_LOG__"
  case "$line" in
    *'"metadata.bundle"'*)
      printf '{"id":"%s","result":{"metadata":{"Type":"Movie","Name":"Matrix","OriginalLanguage":"en","ProviderIds":{"Tmdb":"603"}},"images":{"images":[{"Type":"Primary","Url":"https://image.example/p.jpg"}],"originalLanguageMode":true},"credits":{"cast":[{"Id":"1","Name":"Keanu"}],"crew":[]},"externalIds":{"ProviderIds":{"Tmdb":"603","Imdb":"tt0133093"}},"trailers":{"trailers":[{"Name":"Official","Url":"https://video.example/t"}]}}}\n' "$id"
      ;;
    *'"metadata.images"'*)
      printf '{"id":"%s","result":{"images":[{"Type":"Primary","Url":"https://image.example/ja.jpg"}],"originalLanguageMode":true}}\n' "$id"
      ;;
    *)
      printf '{"id":"%s","error":{"code":"PLUGIN_PROVIDER_NOT_FOUND","message":"unexpected"}}\n' "$id"
      ;;
  esac
done
"#
        .replace(
            "__CALL_LOG__",
            call_log.to_str().ok_or("utf8 call log path")?,
        );
        tokio::fs::write(&entrypoint, script).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test Bundle Reuse",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "providerKey": "tmdb",
                "capabilities": [
                    "metadata.search",
                    "metadata.bundle",
                    "metadata.get",
                    "metadata.images",
                    "metadata.credits",
                    "metadata.externalIds",
                    "metadata.trailers"
                ],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        plugins.install(PLUGIN_ID).await?;
        let client = plugins.scraper_client(PLUGIN_ID).await?;

        let bundle = client
            .bundle(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "603",
                "zh-CN",
            ))
            .await?;
        assert_eq!(bundle.metadata.title.as_deref(), Some("Matrix"));

        let meta = client
            .get(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "603",
                "zh-CN",
            ))
            .await?;
        assert_eq!(meta.title.as_deref(), Some("Matrix"));

        let mut same_lang_images =
            super::ScraperImageRequest::new(super::ScraperItemType::Movie, "603", "zh-CN");
        same_lang_images.original_language = Some("en".to_owned());
        let images = client.images(same_lang_images).await?;
        assert_eq!(images.images.len(), 1);
        assert_eq!(images.images[0].url, "https://image.example/p.jpg");

        let credits = client
            .credits(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "603",
                "zh-CN",
            ))
            .await?;
        assert_eq!(credits.cast[0].name.as_deref(), Some("Keanu"));

        let external_ids = client
            .external_ids(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "603",
                "zh-CN",
            ))
            .await?;
        assert_eq!(
            external_ids.provider_ids.get("Imdb").map(String::as_str),
            Some("tt0133093")
        );

        let trailers = client
            .trailers(super::ScraperGetRequest::new(
                super::ScraperItemType::Movie,
                "603",
                "zh-CN",
            ))
            .await?;
        assert_eq!(trailers.trailers.len(), 1);

        let calls_after_reuse = tokio::fs::read_to_string(&call_log).await?.lines().count();
        assert_eq!(
            calls_after_reuse, 1,
            "all five single-capability calls should reuse the cached metadata.bundle"
        );

        // Requesting images for a different originalLanguage when originalLanguageMode=true
        // must bypass the bundle cache and fetch fresh language-specific images.
        let mut other_lang_images =
            super::ScraperImageRequest::new(super::ScraperItemType::Movie, "603", "zh-CN");
        other_lang_images.original_language = Some("ja".to_owned());
        let refreshed_images = client.images(other_lang_images).await?;
        assert_eq!(
            refreshed_images.images[0].url,
            "https://image.example/ja.jpg"
        );
        assert_eq!(
            tokio::fs::read_to_string(&call_log).await?.lines().count(),
            2
        );

        plugins.stop_all().await;
        database.close().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn season_bundle_with_episodes_array_hydrates_episode_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        const PLUGIN_ID: &str = "org.lux.test-season-bundle-hydrate";
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        let binaries_dir = plugin_dir.join("binaries");
        tokio::fs::create_dir_all(&binaries_dir).await?;
        let call_log = root.path().join("season-bundle-calls.log");
        let entrypoint = binaries_dir.join("plugin");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.shutdown"'*)
      printf '{"id":"%s","result":{}}\n' "$id"
      exit 0
      ;;
  esac
  printf '%s\n' "$line" >> "__CALL_LOG__"
  printf '{"id":"%s","result":{"metadata":{"Type":"Season","Name":"Season 1","ProviderIds":{"Tmdb":"s1"},"Episodes":[{"SeasonNumber":1,"EpisodeNumber":1,"Name":"Ep 1","Overview":"Pilot","ProviderIds":{"Tmdb":"ep1"}},{"SeasonNumber":2,"EpisodeNumber":1,"Name":"Wrong Season","Overview":"Ignore","ProviderIds":{"Tmdb":"wrong"}}]},"images":{"images":[]},"credits":{"cast":[],"crew":[]},"externalIds":{"ProviderIds":{}},"trailers":{"trailers":[]}}}\n' "$id"
done
"#
        .replace(
            "__CALL_LOG__",
            call_log.to_str().ok_or("utf8 call log path")?,
        );
        tokio::fs::write(&entrypoint, script).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test Season Bundle Hydrate",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "providerKey": "tmdb",
                "capabilities": ["metadata.search", "metadata.bundle", "metadata.get"],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        plugins.install(PLUGIN_ID).await?;
        let client = plugins.scraper_client(PLUGIN_ID).await?;

        let season_bundle = client
            .bundle(super::ScraperGetRequest::for_season("207468", 1, "zh-CN"))
            .await?;
        assert_eq!(season_bundle.metadata.title.as_deref(), Some("Season 1"));

        let ep1 = client
            .get(super::ScraperGetRequest::for_episode(
                "207468", 1, 1, "zh-CN",
            ))
            .await?;
        assert_eq!(ep1.title.as_deref(), Some("Ep 1"));
        assert_eq!(ep1.overview.as_deref(), Some("Pilot"));
        assert_eq!(ep1.provider_id("tmdb"), Some("ep1"));

        assert_eq!(
            tokio::fs::read_to_string(&call_log).await?.lines().count(),
            1,
            "episode get should hit cache hydrated by season metadata.bundle"
        );

        plugins.stop_all().await;
        database.close().await;
        Ok(())
    }
}

impl ScraperSearchResult {
    pub fn selected_provider_entry(&self, selected_provider: &str) -> Option<(&str, &str)> {
        let selected_provider = selected_provider.trim();
        if selected_provider.is_empty() {
            return None;
        }
        let short_provider = selected_provider
            .rsplit(['.', ':', '/'])
            .next()
            .unwrap_or(selected_provider);
        let entry = self
            .provider_ids
            .iter()
            .find(|(provider, _)| provider.eq_ignore_ascii_case(selected_provider));
        let entry = entry.or_else(|| {
            (short_provider != selected_provider)
                .then(|| {
                    self.provider_ids
                        .iter()
                        .find(|(provider, _)| provider.eq_ignore_ascii_case(short_provider))
                })
                .flatten()
        });
        entry.map(|(provider, id)| (provider.as_str(), id.as_str()))
    }

    pub fn provider_id(&self, provider: &str) -> Option<&str> {
        self.provider_ids
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(provider))
            .map(|(_, value)| value.as_str())
    }

    pub fn first_provider_id(&self) -> Option<&str> {
        self.provider_ids.values().next().map(String::as_str)
    }
}

/// Derives the provider namespace used by legacy manifests that predate the
/// explicit `providerKey` metadata field.
pub fn provider_key_from_plugin_id(plugin_id: &str) -> String {
    plugin_id
        .trim()
        .rsplit(['.', ':', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub fn provider_id_for_key<'a>(
    provider_ids: &'a BTreeMap<String, String>,
    provider_key: &str,
) -> Option<&'a str> {
    let provider_key = provider_key.trim();
    if provider_key.is_empty() {
        return None;
    }
    let short_provider = provider_key_from_plugin_id(provider_key);
    provider_ids
        .iter()
        .find(|(provider, value)| {
            !value.trim().is_empty()
                && (provider.eq_ignore_ascii_case(provider_key)
                    || provider.eq_ignore_ascii_case(&short_provider))
        })
        .map(|(_, value)| value.as_str())
}

fn scraper_id_matches_provider(
    selected_scraper: &str,
    plugin_id: Option<&str>,
    provider_key: &str,
    aliases: &[String],
) -> bool {
    let selected_scraper = selected_scraper.trim();
    !selected_scraper.is_empty()
        && (plugin_id.is_some_and(|plugin_id| selected_scraper.eq_ignore_ascii_case(plugin_id))
            || selected_scraper.eq_ignore_ascii_case(provider_key)
            || aliases
                .iter()
                .any(|alias| selected_scraper.eq_ignore_ascii_case(alias)))
}

pub(crate) fn metadata_capability_for_method(method: &str) -> Option<&'static str> {
    Some(match method {
        "metadata.search" => METADATA_SEARCH_CAPABILITY,
        "metadata.get" => METADATA_GET_CAPABILITY,
        "metadata.bundle" => METADATA_BUNDLE_CAPABILITY,
        "metadata.images" => METADATA_IMAGES_CAPABILITY,
        "metadata.credits" => METADATA_CREDITS_CAPABILITY,
        "metadata.externalIds" => METADATA_EXTERNAL_IDS_CAPABILITY,
        "metadata.trailers" => METADATA_TRAILERS_CAPABILITY,
        _ => return None,
    })
}

/// Whether a plugin declares `metadata.search` and can therefore act as a library scraper.
///
/// A `type: metadata` plugin may legitimately answer only `ratings.*` or only `metadata.images`;
/// such a plugin is not a scraper, because every scraper role starts with a search. The check is
/// case-insensitive to match how the per-method capability gate compares declarations.
pub(crate) fn declares_metadata_search(capabilities: &[String]) -> bool {
    capabilities
        .iter()
        .any(|declared| declared.eq_ignore_ascii_case(METADATA_SEARCH_CAPABILITY))
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScraperMetadata {
    #[serde(rename = "Type", alias = "type", default)]
    pub item_type: Option<String>,
    #[serde(rename = "Name", alias = "name", default)]
    pub title: Option<String>,
    #[serde(rename = "OriginalTitle", alias = "originalTitle", default)]
    pub original_title: Option<String>,
    #[serde(rename = "Overview", alias = "overview", default)]
    pub overview: Option<String>,
    #[serde(rename = "Birthday", alias = "birthday", default)]
    pub birthday: Option<String>,
    #[serde(rename = "Deathday", alias = "deathday", default)]
    pub deathday: Option<String>,
    #[serde(rename = "KnownForDepartment", alias = "knownForDepartment", default)]
    pub known_for_department: Option<String>,
    #[serde(rename = "PlaceOfBirth", alias = "placeOfBirth", default)]
    pub place_of_birth: Option<String>,
    #[serde(rename = "Tagline", alias = "tagline", default)]
    pub tagline: Option<String>,
    #[serde(
        rename = "Website",
        alias = "website",
        alias = "Homepage",
        alias = "homepage",
        default
    )]
    pub website: Option<String>,
    #[serde(rename = "ProductionYear", alias = "productionYear", default)]
    pub production_year: Option<i32>,
    #[serde(
        rename = "Rating",
        alias = "rating",
        alias = "VoteAverage",
        alias = "voteAverage",
        default
    )]
    pub rating: Option<f64>,
    #[serde(
        rename = "Votes",
        alias = "votes",
        alias = "VoteCount",
        alias = "voteCount",
        default
    )]
    pub votes: Option<i64>,
    #[serde(rename = "Runtime", alias = "runtime", default)]
    pub runtime: Option<i32>,
    #[serde(rename = "PremiereDate", alias = "premiereDate", default)]
    pub premiere_date: Option<String>,
    #[serde(rename = "OriginalLanguage", alias = "originalLanguage", default)]
    pub original_language: Option<String>,
    #[serde(rename = "EndDate", alias = "endDate", default)]
    pub end_date: Option<String>,
    #[serde(rename = "Status", alias = "status", default)]
    pub status: Option<String>,
    #[serde(rename = "SetName", alias = "setName", default)]
    pub set_name: Option<String>,
    #[serde(rename = "SetId", alias = "setId", default)]
    pub set_id: Option<String>,
    #[serde(rename = "PosterUrl", alias = "posterUrl", default)]
    pub poster_url: Option<String>,
    #[serde(rename = "BackdropUrl", alias = "backdropUrl", default)]
    pub backdrop_url: Option<String>,
    #[serde(
        rename = "OfficialRating",
        alias = "officialRating",
        alias = "Certification",
        alias = "certification",
        default
    )]
    pub certification: Option<String>,
    #[serde(rename = "Genres", alias = "genres", default)]
    pub genres: Vec<String>,
    #[serde(rename = "Countries", alias = "countries", default)]
    pub countries: Vec<String>,
    #[serde(rename = "Studios", alias = "studios", default)]
    pub studios: Vec<String>,
    #[serde(rename = "ProviderIds", alias = "providerIds", default)]
    pub provider_ids: BTreeMap<String, String>,
    #[serde(rename = "BelongsToCollection", alias = "belongsToCollection", default)]
    pub collection: Option<ScraperCollectionReference>,
    #[serde(rename = "Items", alias = "items", default)]
    pub items: Vec<ScraperMetadataItem>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScraperMetadataBundle {
    pub metadata: ScraperMetadata,
    #[serde(default)]
    pub images: ScraperImagesResponse,
    #[serde(default)]
    pub credits: ScraperCreditsResponse,
    #[serde(rename = "externalIds", alias = "external_ids", default)]
    pub external_ids: ScraperExternalIdsResponse,
    #[serde(default)]
    pub trailers: ScraperTrailersResponse,
}

impl ScraperMetadata {
    pub fn provider_id(&self, provider: &str) -> Option<&str> {
        self.provider_ids
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(provider))
            .map(|(_, value)| value.as_str())
    }

    pub fn first_provider_id(&self) -> Option<&str> {
        self.provider_ids.values().next().map(String::as_str)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperCollectionReference {
    #[serde(
        rename = "Id",
        alias = "id",
        default,
        deserialize_with = "deserialize_optional_string_id"
    )]
    pub provider_id: Option<String>,
    #[serde(rename = "Name", alias = "name", default)]
    pub name: Option<String>,
}

fn deserialize_optional_string_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(Value::Number(value)) if value.is_i64() || value.is_u64() => {
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(serde::de::Error::custom(
            "expected a string or integer provider ID",
        )),
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperMetadataItem {
    #[serde(rename = "Type", alias = "type", default)]
    pub item_type: Option<String>,
    #[serde(rename = "Name", alias = "name", default)]
    pub title: Option<String>,
    #[serde(rename = "ProductionYear", alias = "productionYear", default)]
    pub production_year: Option<i32>,
    #[serde(rename = "ProviderIds", alias = "providerIds", default)]
    pub provider_ids: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScraperImagesResponse {
    #[serde(default)]
    pub images: Vec<ScraperImage>,
    #[serde(default, rename = "originalLanguageMode")]
    pub original_language_mode: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScraperImage {
    #[serde(rename = "Type", alias = "type", default)]
    pub image_type: String,
    #[serde(rename = "Url", alias = "url")]
    pub url: String,
    #[serde(rename = "ThumbnailUrl", alias = "thumbnailUrl", default)]
    pub thumbnail_url: Option<String>,
    #[serde(rename = "Language", alias = "language", default)]
    pub language: Option<String>,
    #[serde(rename = "Width", alias = "width", default)]
    pub width: Option<i32>,
    #[serde(rename = "Height", alias = "height", default)]
    pub height: Option<i32>,
    #[serde(rename = "ProviderName", alias = "providerName", default)]
    pub provider_name: Option<String>,
    #[serde(
        rename = "Crop",
        alias = "crop",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub crop: Option<ImageCropSpec>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperCreditsResponse {
    #[serde(default)]
    pub cast: Vec<ScraperActorCredit>,
    #[serde(default)]
    pub crew: Vec<ScraperCrewCredit>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperActorCredit {
    #[serde(rename = "Id", alias = "id")]
    pub provider_id: String,
    #[serde(rename = "Name", alias = "name", default)]
    pub name: Option<String>,
    #[serde(rename = "Character", alias = "character", default)]
    pub character: Option<String>,
    #[serde(rename = "Order", alias = "order", default)]
    pub order: Option<i32>,
    #[serde(rename = "ProfileUrl", alias = "profileUrl", default)]
    pub profile_url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperCrewCredit {
    #[serde(rename = "Id", alias = "id", default)]
    pub provider_id: String,
    #[serde(rename = "Name", alias = "name", default)]
    pub name: Option<String>,
    #[serde(rename = "Job", alias = "job", default)]
    pub job: Option<String>,
    #[serde(rename = "Department", alias = "department", default)]
    pub department: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperExternalIdsResponse {
    #[serde(rename = "ProviderIds", alias = "providerIds", default)]
    pub provider_ids: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperTrailersResponse {
    #[serde(default)]
    pub trailers: Vec<ScraperTrailer>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ScraperTrailer {
    #[serde(rename = "Name", alias = "name", default)]
    pub name: Option<String>,
    #[serde(rename = "Url", alias = "url", default)]
    pub url: Option<String>,
    #[serde(rename = "Type", alias = "type", default)]
    pub video_type: Option<String>,
    #[serde(rename = "Official", alias = "official", default)]
    pub official: Option<bool>,
    #[serde(rename = "PublishedAt", alias = "publishedAt", default)]
    pub published_at: Option<String>,
}

#[derive(Clone)]
pub struct ScraperPluginClient {
    plugins: PluginService,
    plugin_id: String,
    provider_key: String,
    aliases: Vec<String>,
    supported_item_types: Vec<String>,
    capability_cache: Arc<OnceCell<Option<Vec<String>>>>,
    response_cache: ProviderResponseCache,
    backoff: Arc<ScraperBackoffRegistry>,
    resources: Option<ResourceMetrics>,
}

impl ScraperPluginClient {
    pub(crate) fn new_with_provider_key_and_capabilities(
        plugins: PluginService,
        plugin_id: impl Into<String>,
        provider_key: impl Into<String>,
        aliases: Vec<String>,
        capabilities: Option<Vec<String>>,
        response_cache: ProviderResponseCache,
    ) -> Self {
        let capability_cache = Arc::new(OnceCell::new());
        if let Some(capabilities) = capabilities {
            let _ = capability_cache.set(Some(capabilities));
        }
        Self {
            plugins,
            plugin_id: plugin_id.into(),
            provider_key: provider_key.into(),
            aliases,
            supported_item_types: Vec::new(),
            capability_cache,
            response_cache,
            backoff: Arc::new(ScraperBackoffRegistry::new()),
            resources: None,
        }
    }

    pub(crate) fn with_backoff_registry(mut self, backoff: Arc<ScraperBackoffRegistry>) -> Self {
        self.backoff = backoff;
        self
    }

    pub(crate) fn with_supported_item_types(mut self, supported_item_types: Vec<String>) -> Self {
        self.supported_item_types = supported_item_types;
        self
    }

    pub fn supported_item_types(&self) -> &[String] {
        &self.supported_item_types
    }

    pub fn supports_item_type(&self, item_type: &str) -> bool {
        if self.supported_item_types.is_empty() {
            return true;
        }
        let item_type = item_type.trim();
        self.supported_item_types
            .iter()
            .any(|supported| supported.eq_ignore_ascii_case(item_type))
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn provider_key(&self) -> &str {
        &self.provider_key
    }

    fn matches_scraper_id(&self, selected_scraper: &str) -> bool {
        scraper_id_matches_provider(
            selected_scraper,
            Some(&self.plugin_id),
            &self.provider_key,
            &self.aliases,
        )
    }

    pub(crate) fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.response_cache.with_resource_metrics(resources.clone());
        self.resources = Some(resources);
        self
    }

    pub(crate) async fn clear_response_cache(&self) {
        self.response_cache.clear().await;
    }

    pub(crate) async fn flush_response_cache(&self) {
        self.response_cache.flush().await;
    }

    pub async fn search(
        &self,
        request: ScraperSearchRequest,
    ) -> Result<ScraperSearchResponse, ScraperError> {
        let value = self.call("metadata.search", request).await?;
        decode_search_response_ref(&value)
    }

    pub async fn get(&self, request: ScraperGetRequest) -> Result<ScraperMetadata, ScraperError> {
        let value = self.call("metadata.get", request).await?;
        decode_metadata_response_ref(&value)
    }

    pub async fn bundle(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperMetadataBundle, ScraperError> {
        let value = self.call("metadata.bundle", request).await?;
        decode_bundle_response_ref(&value)
    }

    pub async fn images(
        &self,
        request: ScraperImageRequest,
    ) -> Result<ScraperImagesResponse, ScraperError> {
        let value = self.call("metadata.images", request).await?;
        decode_images_response_ref(&value)
    }

    pub async fn credits(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperCreditsResponse, ScraperError> {
        let value = self.call("metadata.credits", request).await?;
        decode_credits_response_ref(&value)
    }

    pub async fn external_ids(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperExternalIdsResponse, ScraperError> {
        let value = self.call("metadata.externalIds", request).await?;
        deserialize_value_ref(&value)
    }

    pub async fn trailers(
        &self,
        request: ScraperGetRequest,
    ) -> Result<ScraperTrailersResponse, ScraperError> {
        let value = self.call("metadata.trailers", request).await?;
        deserialize_value_ref(&value)
    }

    async fn call<T: Serialize>(
        &self,
        method: &str,
        params: T,
    ) -> Result<Arc<Value>, ScraperError> {
        let params = serde_json::to_value(params)
            .map_err(|error| ScraperError::InvalidResponse(error.to_string()))?;
        self.call_value(method, params).await
    }

    pub(crate) async fn call_value(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Arc<Value>, ScraperError> {
        if let Some(capability) = metadata_capability_for_method(method) {
            let capabilities = self
                .capability_cache
                .get_or_init(|| async { self.plugins.scraper_capabilities(&self.plugin_id).await })
                .await;
            if capabilities.as_ref().is_some_and(|capabilities| {
                !capabilities
                    .iter()
                    .any(|declared| declared.eq_ignore_ascii_case(capability))
            }) {
                return Err(ScraperError::UnsupportedCapability(capability.to_owned()));
            }
        }
        let started = Instant::now();
        let Some(cache_key) = cache_key(&self.plugin_id, method, &params) else {
            let result = self.call_scraper_with_retry(method, params).await;
            self.record_metadata_call(method, false, started);
            return result.map(Arc::new);
        };
        let cache_owner = loop {
            match self.response_cache.begin(&cache_key).await {
                CacheLookup::Hit(value) => {
                    self.record_metadata_call(method, true, started);
                    return Ok(value);
                }
                CacheLookup::Negative => {
                    self.record_metadata_call(method, true, started);
                    return Err(ScraperError::Plugin(PluginServiceError::Runtime(
                        crate::application::plugin_runtime::PluginRuntimeError::Plugin {
                            code: "PLUGIN_PROVIDER_NOT_FOUND".to_owned(),
                            message: "cached scraper result was not found".to_owned(),
                        },
                    )));
                }
                CacheLookup::Wait(waiter) => waiter.await,
                CacheLookup::Owner(owner) => break owner,
            }
        };
        if let Some(extracted) = self.extract_from_cached_bundle(method, &params).await {
            cache_owner.finish();
            self.record_metadata_call(method, true, started);
            return Ok(Arc::new(extracted));
        }
        let season_hydration_params = (matches!(method, "metadata.get" | "metadata.bundle")
            && params.get("itemType").and_then(Value::as_str) == Some("Season"))
        .then(|| params.clone());
        let result = self.call_scraper_with_retry(method, params).await;
        self.record_metadata_call(method, false, started);
        match result {
            Ok(value) => {
                let value = Arc::new(value);
                self.response_cache
                    .store_shared_for_owner(
                        &cache_owner,
                        Arc::clone(&value),
                        ttl_for_method(method),
                    )
                    .await;
                cache_owner.finish();
                if let Some(season_params) = season_hydration_params.as_ref() {
                    self.hydrate_season_episode_cache(season_params, &value)
                        .await;
                }
                Ok(value)
            }
            Err(error) => {
                if is_negative_scraper_error(&error) {
                    self.response_cache
                        .store_negative_for_owner(&cache_owner, 10 * 60)
                        .await;
                }
                cache_owner.finish();
                Err(error)
            }
        }
    }

    async fn extract_from_cached_bundle(&self, method: &str, params: &Value) -> Option<Value> {
        if !matches!(
            method,
            "metadata.get"
                | "metadata.images"
                | "metadata.credits"
                | "metadata.externalIds"
                | "metadata.trailers"
        ) {
            return None;
        }
        let bundle_params = bundle_params_for_single_capability(params)?;
        let bundle_key = cache_key(&self.plugin_id, "metadata.bundle", &bundle_params)?;
        let bundle = self.response_cache.peek(&bundle_key).await?;
        extract_capability_from_bundle(method, params, bundle.as_ref())
    }

    async fn hydrate_season_episode_cache(&self, season_params: &Value, season_response: &Value) {
        let Some(provider_id) = season_params
            .get("providerId")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        else {
            return;
        };
        let Some(language) = season_params
            .get("language")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        else {
            return;
        };
        let Some(season_number) = season_params
            .get("seasonNumber")
            .and_then(Value::as_i64)
            .and_then(|value| i32::try_from(value).ok())
        else {
            return;
        };
        let (items, require_episode_type) = match season_response.get("metadata") {
            Some(metadata) => {
                if let Some(items) = metadata
                    .get("Items")
                    .or_else(|| metadata.get("items"))
                    .and_then(Value::as_array)
                {
                    (items, true)
                } else if let Some(episodes) = metadata
                    .get("Episodes")
                    .or_else(|| metadata.get("episodes"))
                    .or_else(|| season_response.get("episodes"))
                    .or_else(|| season_response.get("Episodes"))
                    .and_then(Value::as_array)
                {
                    (episodes, false)
                } else {
                    return;
                }
            }
            None => match season_response
                .get("episodes")
                .or_else(|| season_response.get("Episodes"))
                .and_then(Value::as_array)
            {
                Some(episodes) => (episodes, false),
                None => return,
            },
        };
        let ttl = ttl_for_method("metadata.get");
        for item in items.iter().take(MAX_HYDRATED_SEASON_EPISODES) {
            let Some(item_object) = item.as_object() else {
                continue;
            };
            if require_episode_type {
                let is_episode = item_object
                    .get("Type")
                    .or_else(|| item_object.get("type"))
                    .and_then(Value::as_str)
                    .is_some_and(|item_type| item_type.eq_ignore_ascii_case("Episode"));
                if !is_episode {
                    continue;
                }
            } else if let Some(item_type) = item_object
                .get("Type")
                .or_else(|| item_object.get("type"))
                .and_then(Value::as_str)
                && !item_type.eq_ignore_ascii_case("Episode")
            {
                continue;
            }
            if let Some(item_season) = item_object
                .get("SeasonNumber")
                .or_else(|| item_object.get("seasonNumber"))
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                && item_season != season_number
            {
                continue;
            }
            let Some(episode_number) = item_object
                .get("EpisodeNumber")
                .or_else(|| item_object.get("episodeNumber"))
                .or_else(|| item_object.get("IndexNumber"))
                .or_else(|| item_object.get("indexNumber"))
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .filter(|value| (0..=10000).contains(value))
            else {
                continue;
            };
            let has_provider_ids = item_object
                .get("ProviderIds")
                .or_else(|| item_object.get("providerIds"))
                .and_then(Value::as_object)
                .is_some_and(|ids| !ids.is_empty());
            let has_episode_details = item_object
                .get("Overview")
                .or_else(|| item_object.get("overview"))
                .or_else(|| item_object.get("PremiereDate"))
                .or_else(|| item_object.get("premiereDate"))
                .is_some();
            if !has_provider_ids || !has_episode_details {
                continue;
            }
            let Ok(episode_params) = serde_json::to_value(ScraperGetRequest::for_episode(
                provider_id,
                season_number,
                episode_number,
                language,
            )) else {
                continue;
            };
            let Some(episode_cache_key) =
                cache_key(&self.plugin_id, "metadata.get", &episode_params)
            else {
                continue;
            };
            if let CacheLookup::Owner(episode_owner) =
                self.response_cache.begin(&episode_cache_key).await
            {
                let wrapped = Arc::new(serde_json::json!({ "metadata": item }));
                self.response_cache
                    .store_shared_for_owner(&episode_owner, wrapped, ttl)
                    .await;
                episode_owner.finish();
            }
        }
    }

    async fn call_scraper_with_retry(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, ScraperError> {
        let mut retry_count = 0;
        loop {
            if let Some(wait) = self.backoff.pending_wait(&self.plugin_id, Instant::now()) {
                sleep(wait).await;
            }
            let result = self
                .plugins
                .call_scraper(&self.plugin_id, method, params.clone())
                .await
                .map_err(ScraperError::Plugin);
            match result {
                Ok(value) => {
                    self.backoff.record_success(&self.plugin_id);
                    return Ok(value);
                }
                Err(error) => match classify_scraper_retry(&error) {
                    ScraperRetryDisposition::UpstreamBackoff { retry_after } => {
                        let delay = self.backoff.record_upstream_backoff(
                            &self.plugin_id,
                            Instant::now(),
                            retry_after,
                        );
                        if retry_count < SCRAPER_MAX_RETRIES {
                            retry_count += 1;
                            if let Some(resources) = &self.resources {
                                resources.record_metadata_retry(method);
                            }
                            sleep(delay).await;
                            continue;
                        }
                        return Err(error);
                    }
                    ScraperRetryDisposition::ProcessRetry if retry_count < SCRAPER_MAX_RETRIES => {
                        retry_count += 1;
                        if let Some(resources) = &self.resources {
                            resources.record_metadata_retry(method);
                        }
                        sleep(SCRAPER_RETRY_DELAY * retry_count).await;
                    }
                    ScraperRetryDisposition::ProcessRetry | ScraperRetryDisposition::FailFast => {
                        return Err(error);
                    }
                },
            }
        }
    }

    fn record_metadata_call(&self, method: &str, cache_hit: bool, started: Instant) {
        let Some(resources) = &self.resources else {
            return;
        };
        resources.record_metadata_request(method, cache_hit);
        resources.record_metadata_stage(method, started.elapsed());
    }
}

fn bundle_params_for_single_capability(params: &Value) -> Option<Value> {
    let item_type =
        serde_json::from_value::<ScraperItemType>(params.get("itemType")?.clone()).ok()?;
    let provider_id = params
        .get("providerId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?;
    let language = params
        .get("language")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?;
    let season_number = params
        .get("seasonNumber")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok());
    let episode_number = params
        .get("episodeNumber")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok());
    serde_json::to_value(ScraperGetRequest {
        item_type,
        provider_id: provider_id.to_owned(),
        language: language.to_owned(),
        season_number,
        episode_number,
    })
    .ok()
}

fn extract_capability_from_bundle(method: &str, params: &Value, bundle: &Value) -> Option<Value> {
    match method {
        "metadata.get" => {
            let metadata = bundle.get("metadata").filter(|value| value.is_object())?;
            Some(serde_json::json!({ "metadata": metadata }))
        }
        "metadata.images" => {
            let images = bundle.get("images").filter(|value| value.is_object())?;
            images.get("images").and_then(Value::as_array)?;
            if let Some(requested_original_language) = params
                .get("originalLanguage")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                && images
                    .get("originalLanguageMode")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                let bundle_original_language = bundle
                    .get("metadata")
                    .and_then(|meta| {
                        meta.get("OriginalLanguage")
                            .or_else(|| meta.get("originalLanguage"))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())?;
                if !bundle_original_language.eq_ignore_ascii_case(requested_original_language) {
                    return None;
                }
            }
            Some(images.clone())
        }
        "metadata.credits" => bundle
            .get("credits")
            .filter(|value| value.is_object())
            .cloned(),
        "metadata.externalIds" => bundle
            .get("externalIds")
            .or_else(|| bundle.get("external_ids"))
            .filter(|value| value.is_object())
            .cloned(),
        "metadata.trailers" => bundle
            .get("trailers")
            .filter(|value| value.is_object())
            .cloned(),
        _ => None,
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ScraperRetryDisposition {
    FailFast,
    ProcessRetry,
    UpstreamBackoff { retry_after: Option<Duration> },
}

fn classify_scraper_retry(error: &ScraperError) -> ScraperRetryDisposition {
    use crate::application::plugin_runtime::PluginRuntimeError;

    match error {
        ScraperError::Plugin(PluginServiceError::Runtime(
            PluginRuntimeError::Io(_) | PluginRuntimeError::Exited,
        )) => ScraperRetryDisposition::ProcessRetry,
        ScraperError::Plugin(PluginServiceError::Runtime(PluginRuntimeError::Timeout)) => {
            ScraperRetryDisposition::UpstreamBackoff { retry_after: None }
        }
        ScraperError::Plugin(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
            code,
            message,
        })) => match code.trim().to_ascii_uppercase().as_str() {
            "PLUGIN_RATE_LIMITED" => ScraperRetryDisposition::UpstreamBackoff {
                retry_after: parse_retry_after_hint(message),
            },
            "PLUGIN_TIMEOUT" => ScraperRetryDisposition::UpstreamBackoff { retry_after: None },
            // Fail fast on PLUGIN_AUTH_FAILED, PLUGIN_PROVIDER_NOT_FOUND, PLUGIN_INVALID_CONFIG,
            // PLUGIN_NOT_SUPPORTED, and any other non-transient plugin error code.
            _ => ScraperRetryDisposition::FailFast,
        },
        _ => ScraperRetryDisposition::FailFast,
    }
}

#[cfg(test)]
fn retryable_scraper_error(error: &ScraperError) -> bool {
    !matches!(
        classify_scraper_retry(error),
        ScraperRetryDisposition::FailFast
    )
}

fn is_negative_scraper_error(error: &ScraperError) -> bool {
    match error {
        ScraperError::Provider(message) => {
            let message = message.to_ascii_lowercase();
            message.contains("not found") || message.contains("404")
        }
        ScraperError::Plugin(PluginServiceError::Runtime(
            crate::application::plugin_runtime::PluginRuntimeError::Plugin { code, .. },
        )) => {
            let code = code.to_ascii_lowercase();
            code == "not_found"
                || code == "notfound"
                || code == "404"
                || code == "plugin_provider_not_found"
        }
        ScraperError::Plugin(_)
        | ScraperError::Storage(_)
        | ScraperError::UnsupportedCapability(_)
        | ScraperError::InvalidResponse(_) => false,
    }
}

#[derive(Clone)]
pub struct ScraperResolver {
    database: Database,
    plugins: PluginService,
    resources: Option<ResourceMetrics>,
    client_cache: ScraperClientCache,
}

#[derive(Default)]
struct ScraperClientCacheInner {
    revision: u64,
    clients: HashMap<String, Arc<OnceCell<ScraperPluginClient>>>,
}

type ScraperClientCache = Arc<RwLock<ScraperClientCacheInner>>;

#[derive(Clone)]
pub struct ResolvedScraper {
    pub scraper_id: String,
    pub role: LibraryScraperRole,
    pub provider: ScraperProvider,
}

impl ResolvedScraper {
    pub fn supports_item_type(&self, item_type: &str) -> bool {
        self.provider.supports_item_type(item_type)
    }
}

impl ScraperResolver {
    pub fn new(database: Database, plugins: PluginService) -> Self {
        Self {
            database,
            plugins,
            resources: None,
            client_cache: Arc::new(RwLock::new(ScraperClientCacheInner::default())),
        }
    }

    pub(crate) fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Clears the response cache shared by every client this resolver builds.
    ///
    /// Assemblies that pass a `ScraperProvider::unconfigured()` placeholder to a service still
    /// scrape through this resolver, so the cache lives on its `PluginService` and a clear on the
    /// placeholder adapter alone would be a no-op.
    pub(crate) async fn clear_response_cache(&self) {
        self.plugins.provider_cache().clear().await;
    }

    pub(crate) async fn flush_response_cache(&self) {
        self.plugins.flush_provider_cache().await;
    }

    async fn client_for_scraper(
        &self,
        scraper_id: &str,
    ) -> Result<ScraperPluginClient, ScraperError> {
        loop {
            let revision = self.plugins.scraper_client_revision();
            let cached_cell = {
                let cache = self.client_cache.read().await;
                if cache.revision == revision {
                    cache.clients.get(scraper_id).cloned()
                } else {
                    None
                }
            };
            let cell = match cached_cell {
                Some(cell) => cell,
                None => {
                    let mut cache = self.client_cache.write().await;
                    if cache.revision > revision {
                        continue;
                    }
                    if cache.revision != revision {
                        cache.clients.clear();
                        cache.revision = revision;
                    }
                    if let Some(cell) = cache.clients.get(scraper_id) {
                        Arc::clone(cell)
                    } else {
                        let cell = Arc::new(OnceCell::new());
                        cache
                            .clients
                            .insert(scraper_id.to_owned(), Arc::clone(&cell));
                        cell
                    }
                }
            };
            let result = cell
                .get_or_try_init(|| async { self.plugins.scraper_client(scraper_id).await })
                .await;
            if self.plugins.scraper_client_revision() != revision {
                continue;
            }
            return result.cloned().map_err(ScraperError::Plugin);
        }
    }

    pub async fn for_item(
        &self,
        item_id: &str,
    ) -> Result<Option<ScraperPluginClient>, ScraperError> {
        let Some(scraper) = self.for_item_ordered(item_id).await?.into_iter().next() else {
            return Ok(None);
        };
        match scraper.provider {
            ScraperProvider::Generic(client) => Ok(Some(*client)),
            ScraperProvider::Adapter(_) => Ok(None),
        }
    }

    /// The plugin display name for a configured scraper, when the plugin catalog knows it.
    pub(crate) async fn scraper_display_name(&self, scraper_id: &str) -> Option<String> {
        self.plugins.scraper_display_name(scraper_id).await
    }

    async fn resolve_configured_scrapers(
        &self,
        configured: &[StoredLibraryScraper],
        legacy_scraper_id: Option<&str>,
    ) -> Result<Vec<ResolvedScraper>, ScraperError> {
        let mut resolved = Vec::with_capacity(configured.len());
        let mut first_error = None;
        for scraper in configured {
            let role = scraper
                .role
                .parse::<LibraryScraperRole>()
                .map_err(|error| ScraperError::InvalidResponse(error.to_string()))?;
            let client = match self.client_for_scraper(&scraper.scraper_id).await {
                Ok(client) => {
                    if let Some(resources) = &self.resources {
                        client.with_resource_metrics(resources.clone())
                    } else {
                        client
                    }
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            resolved.push(ResolvedScraper {
                scraper_id: scraper.scraper_id.clone(),
                role,
                provider: ScraperProvider::from_scraper(client),
            });
        }
        if resolved.is_empty()
            && let Some(scraper_id) = legacy_scraper_id
        {
            let scraper_id = scraper_id.trim();
            if !scraper_id.is_empty()
                && let Ok(client) = self.client_for_scraper(scraper_id).await
            {
                let client = if let Some(resources) = &self.resources {
                    client.with_resource_metrics(resources.clone())
                } else {
                    client
                };
                resolved.push(ResolvedScraper {
                    scraper_id: scraper_id.to_owned(),
                    role: LibraryScraperRole::Primary,
                    provider: ScraperProvider::from_scraper(client),
                });
            }
        }
        if resolved.is_empty()
            && let Some(error) = first_error
        {
            return Err(error);
        }
        Ok(resolved)
    }

    pub async fn for_item_ordered(
        &self,
        item_id: &str,
    ) -> Result<Vec<ResolvedScraper>, ScraperError> {
        let mut configurations = self
            .database
            .list_item_scraper_configurations_by_ids(&[item_id.to_owned()])
            .await?;
        let (configured, legacy_scraper_id) = configurations
            .remove(item_id)
            .unwrap_or_else(|| (Vec::new(), None));
        self.for_prefetched_configuration(&configured, legacy_scraper_id.as_deref())
            .await
    }

    /// Resolves one item's scraper configuration from rows the caller already read.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4: a metadata job claims a whole batch
    /// of items, so it reads every claimed item's configuration in one
    /// `list_item_scraper_configurations_by_ids` call and resolves each item from that snapshot
    /// instead of running one keyed read per item. Passing the rows a missing item maps to
    /// (empty scrapers, no legacy id) yields the same empty resolution `for_item_ordered` returns.
    pub(crate) async fn for_prefetched_configuration(
        &self,
        configured: &[StoredLibraryScraper],
        legacy_scraper_id: Option<&str>,
    ) -> Result<Vec<ResolvedScraper>, ScraperError> {
        self.resolve_configured_scrapers(configured, legacy_scraper_id)
            .await
    }

    pub(crate) async fn has_selected_scrapers_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Result<bool, ScraperError>>, ScraperError> {
        let configurations = self
            .database
            .list_item_scraper_configurations_by_ids(item_ids)
            .await?;
        let mut available = HashMap::with_capacity(item_ids.len());
        for item_id in item_ids {
            let Some((configured, legacy_scraper_id)) = configurations.get(item_id) else {
                available.insert(item_id.clone(), Ok(false));
                continue;
            };
            let result = self
                .resolve_configured_scrapers(configured, legacy_scraper_id.as_deref())
                .await
                .map(|resolved| !resolved.is_empty());
            available.insert(item_id.clone(), result);
        }
        Ok(available)
    }
}

pub fn decode_search_response(value: Value) -> Result<ScraperSearchResponse, ScraperError> {
    let items = value
        .get("items")
        .cloned()
        .ok_or_else(|| ScraperError::InvalidResponse("scraper response lacks items".to_owned()))?;
    let items = serde_json::from_value(items)
        .map_err(|error| ScraperError::InvalidResponse(error.to_string()))?;
    Ok(ScraperSearchResponse { items })
}

pub fn decode_metadata_response(value: Value) -> Result<ScraperMetadata, ScraperError> {
    decode_wrapped(value, "metadata")
}

pub fn decode_images_response(value: Value) -> Result<ScraperImagesResponse, ScraperError> {
    let images = value
        .get("images")
        .cloned()
        .ok_or_else(|| ScraperError::InvalidResponse("scraper response lacks images".to_owned()))?;
    let images = serde_json::from_value(images)
        .map_err(|error| ScraperError::InvalidResponse(error.to_string()))?;
    Ok(ScraperImagesResponse {
        images,
        original_language_mode: value
            .get("originalLanguageMode")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

pub fn decode_credits_response(value: Value) -> Result<ScraperCreditsResponse, ScraperError> {
    serde_json::from_value(value).map_err(|error| ScraperError::InvalidResponse(error.to_string()))
}

pub fn decode_bundle_response(value: Value) -> Result<ScraperMetadataBundle, ScraperError> {
    serde_json::from_value(value).map_err(|error| ScraperError::InvalidResponse(error.to_string()))
}

fn decode_search_response_ref(value: &Value) -> Result<ScraperSearchResponse, ScraperError> {
    let items = value
        .get("items")
        .ok_or_else(|| ScraperError::InvalidResponse("scraper response lacks items".to_owned()))?;
    let items = deserialize_value_ref(items)?;
    Ok(ScraperSearchResponse { items })
}

fn decode_metadata_response_ref(value: &Value) -> Result<ScraperMetadata, ScraperError> {
    decode_wrapped_ref(value, "metadata")
}

fn decode_images_response_ref(value: &Value) -> Result<ScraperImagesResponse, ScraperError> {
    let images_value = value
        .get("images")
        .ok_or_else(|| ScraperError::InvalidResponse("scraper response lacks images".to_owned()))?;
    Ok(ScraperImagesResponse {
        images: deserialize_value_ref(images_value)?,
        original_language_mode: value
            .get("originalLanguageMode")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn decode_credits_response_ref(value: &Value) -> Result<ScraperCreditsResponse, ScraperError> {
    deserialize_value_ref(value)
}

fn decode_bundle_response_ref(value: &Value) -> Result<ScraperMetadataBundle, ScraperError> {
    deserialize_value_ref(value)
}

fn decode_wrapped_ref<T: serde::de::DeserializeOwned>(
    value: &Value,
    key: &str,
) -> Result<T, ScraperError> {
    let payload = value
        .get(key)
        .ok_or_else(|| ScraperError::InvalidResponse(format!("scraper response lacks {key}")))?;
    deserialize_value_ref(payload)
}

fn deserialize_value_ref<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, ScraperError> {
    T::deserialize(value).map_err(|error| ScraperError::InvalidResponse(error.to_string()))
}

fn decode_wrapped<T: serde::de::DeserializeOwned>(
    value: Value,
    key: &str,
) -> Result<T, ScraperError> {
    let payload = value
        .get(key)
        .cloned()
        .ok_or_else(|| ScraperError::InvalidResponse(format!("scraper response lacks {key}")))?;
    serde_json::from_value(payload)
        .map_err(|error| ScraperError::InvalidResponse(error.to_string()))
}

#[derive(Debug)]
pub enum ScraperError {
    Plugin(PluginServiceError),
    Storage(StorageError),
    UnsupportedCapability(String),
    Provider(String),
    InvalidResponse(String),
}

impl_display_error! {
    ScraperError {
        Self::Plugin(error) => delegate(error);
        Self::Storage(error) => delegate(error);
        Self::UnsupportedCapability(capability) => "scraper capability unavailable: {capability}";
        Self::Provider(error) => delegate(error);
        Self::InvalidResponse(message) => "invalid scraper response: {message}";
    }
    from {
        StorageError => Storage,
    }
}

/// Stable, host-owned classification of a scraper failure.
///
/// Administrators get one specific reason instead of "the scraper is unavailable": was the plugin
/// never installed, disabled, missing configuration, out of capabilities, timed out, crashed, or
/// did the upstream reject the request? The variants are translated from [`ScraperError`] and from
/// the plugin-reported codes documented in `docs/PLUGIN-SDK.md` §5.4, so neither an upstream URL nor
/// a plugin-supplied message ever reaches a response body or a log line.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ScraperFailureCause {
    /// The installed plugin does not declare the capability the host asked for.
    UnsupportedCapability,
    Storage,
    /// A provider implementation reported a request failure without a stable plugin code.
    ProviderFailed,
    InvalidResponse,
    PluginNotInstalled,
    PluginDisabled,
    PluginUnsupported,
    PluginInvalidRequest,
    PluginConfigInvalid,
    PluginNotReady,
    PluginInvalidResponse,
    PluginAssetFailed,
    PluginConfigIoFailed,
    /// The plugin process could not be started (`RuntimeError::Io`).
    PluginStartFailed,
    PluginProtocolFailed,
    PluginTimeout,
    PluginExited,
    PluginStoreFailed,
    /// The plugin reported `PLUGIN_TIMEOUT` (upstream timeout inside the plugin).
    UpstreamTimeout,
    /// The plugin reported `PLUGIN_UNAVAILABLE` (upstream unreachable).
    UpstreamUnavailable,
    UpstreamRateLimited,
    UpstreamAuthFailed,
    UpstreamNotFound,
    UpstreamInvalidResponse,
    PluginInternal,
    PluginReportedUnknown,
}

impl ScraperFailureCause {
    pub fn from_error(error: &ScraperError) -> Self {
        use crate::application::{plugin_runtime::PluginRuntimeError, plugins::PluginServiceError};

        match error {
            ScraperError::UnsupportedCapability(_) => Self::UnsupportedCapability,
            ScraperError::Storage(_) => Self::Storage,
            ScraperError::Provider(_) => Self::ProviderFailed,
            ScraperError::InvalidResponse(_) => Self::InvalidResponse,
            ScraperError::Plugin(error) => match error {
                PluginServiceError::UnknownPlugin(_) => Self::PluginNotInstalled,
                PluginServiceError::Unavailable(_)
                | PluginServiceError::PermissionApprovalRequired(_) => Self::PluginDisabled,
                PluginServiceError::Unsupported(_)
                | PluginServiceError::IncompatibleEdition { .. } => Self::PluginUnsupported,
                PluginServiceError::InvalidRequest(_) => Self::PluginInvalidRequest,
                PluginServiceError::InvalidConfig => Self::PluginConfigInvalid,
                PluginServiceError::NoUpdate
                | PluginServiceError::BuiltinPluginCannotBeUninstalled(_) => Self::PluginNotReady,
                PluginServiceError::InvalidResponse => Self::PluginInvalidResponse,
                PluginServiceError::ImageAsset(_) => Self::PluginAssetFailed,
                PluginServiceError::ConfigIo(_) => Self::PluginConfigIoFailed,
                PluginServiceError::Runtime(error) => match error {
                    PluginRuntimeError::UnknownPlugin(_) => Self::PluginNotInstalled,
                    PluginRuntimeError::Io(_) => Self::PluginStartFailed,
                    PluginRuntimeError::Json(_) | PluginRuntimeError::Protocol(_) => {
                        Self::PluginProtocolFailed
                    }
                    PluginRuntimeError::Timeout => Self::PluginTimeout,
                    PluginRuntimeError::Exited => Self::PluginExited,
                    PluginRuntimeError::Plugin { code, .. } => Self::reported(code),
                },
                PluginServiceError::Store(_) => Self::PluginStoreFailed,
                PluginServiceError::Storage(_) => Self::Storage,
            },
        }
    }

    /// Classifies the stable codes a plugin may return in `error.code`.
    ///
    /// Unknown codes stay generic: the host never echoes plugin-supplied text.
    fn reported(code: &str) -> Self {
        match code.trim().to_ascii_uppercase().as_str() {
            "PLUGIN_TIMEOUT" => Self::UpstreamTimeout,
            "PLUGIN_UNAVAILABLE" => Self::UpstreamUnavailable,
            "PLUGIN_RATE_LIMITED" => Self::UpstreamRateLimited,
            "PLUGIN_AUTH_FAILED" => Self::UpstreamAuthFailed,
            "PLUGIN_PROVIDER_NOT_FOUND" | "NOT_FOUND" | "NOTFOUND" | "404" => {
                Self::UpstreamNotFound
            }
            "PLUGIN_INVALID_RESPONSE" => Self::UpstreamInvalidResponse,
            "PLUGIN_INVALID_REQUEST" => Self::PluginInvalidRequest,
            "PLUGIN_INTERNAL_ERROR" => Self::PluginInternal,
            _ => Self::PluginReportedUnknown,
        }
    }

    /// The stable code used in logs and in job failure records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedCapability => "UNSUPPORTED_CAPABILITY",
            Self::Storage => "STORAGE_ERROR",
            Self::ProviderFailed => "PROVIDER_ERROR",
            Self::InvalidResponse => "SCRAPER_INVALID_RESPONSE",
            Self::PluginNotInstalled => "PLUGIN_UNKNOWN",
            Self::PluginDisabled => "PLUGIN_UNAVAILABLE",
            Self::PluginUnsupported => "PLUGIN_UNSUPPORTED",
            Self::PluginInvalidRequest => "PLUGIN_INVALID_REQUEST",
            Self::PluginConfigInvalid => "PLUGIN_CONFIG_INVALID",
            Self::PluginNotReady => "PLUGIN_NOT_READY",
            Self::PluginInvalidResponse => "PLUGIN_INVALID_RESPONSE",
            Self::PluginAssetFailed => "PLUGIN_ASSET_FAILED",
            Self::PluginConfigIoFailed => "PLUGIN_CONFIG_IO_FAILED",
            Self::PluginStartFailed => "PLUGIN_IO_FAILED",
            Self::PluginProtocolFailed => "PLUGIN_PROTOCOL_FAILED",
            Self::PluginTimeout => "PLUGIN_TIMEOUT",
            Self::PluginExited => "PLUGIN_EXITED",
            Self::PluginStoreFailed => "PLUGIN_STORE_FAILED",
            Self::UpstreamTimeout => "PLUGIN_REPORTED_TIMEOUT",
            Self::UpstreamUnavailable => "PLUGIN_REPORTED_UNAVAILABLE",
            Self::UpstreamRateLimited => "PLUGIN_REPORTED_RATE_LIMITED",
            Self::UpstreamAuthFailed => "PLUGIN_REPORTED_AUTH_FAILED",
            Self::UpstreamNotFound => "PLUGIN_REPORTED_NOT_FOUND",
            Self::UpstreamInvalidResponse => "PLUGIN_REPORTED_INVALID_RESPONSE",
            Self::PluginInternal => "PLUGIN_REPORTED_INTERNAL_ERROR",
            Self::PluginReportedUnknown => "PLUGIN_REPORTED_ERROR",
        }
    }
}

impl fmt::Display for ScraperFailureCause {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
