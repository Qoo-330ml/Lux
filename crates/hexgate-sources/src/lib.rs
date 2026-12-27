//! Resource sources (PanSou, Anime, Dian115, PT, TG) and downloaders (qBittorrent, Transmission).

pub mod anime;
pub mod bencode;
pub mod dian115;
pub mod downloaders;
pub mod pansou;
pub mod pt;
pub mod ptadapter;
pub mod ptcatalog;
pub mod tg;
pub mod tg_index;
pub mod tg_mtproto;

use async_trait::async_trait;
use hexgate_core::{HexError, Result};
use hexgate_subscription::CandidateInput;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Standard search query shared across `ResourceSource` implementations.
/// Field layout is kept strictly backwards-compatible with downstream callers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    pub keyword: String,
    pub tmdb_id: Option<i64>,
    pub imdb_id: Option<String>,
    pub media_type: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
}

/// Rich resource item returned by extended source APIs (aligned with Go `vfsplugin.SourceItem`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceItem {
    #[serde(default)]
    pub external_id: String,
    #[serde(default)]
    pub source_kind: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail_url: String,
    #[serde(default)]
    pub download_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub receive_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ed2k: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub info_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub imdb_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub douban_id: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub season: i32,
    #[serde(default)]
    pub episode: i32,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeders: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leechers: Option<i32>,
    #[serde(default)]
    pub published_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_and_run: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_hint: Vec<String>,
    #[serde(default)]
    pub requires_unlock: bool,
    #[serde(default)]
    pub unlock_cost: i32,
    #[serde(default)]
    pub unlocked: bool,
}

/// Canonical 32-hex candidate fingerprint shared across source ingestion, feed polling,
/// candidate persistence, and dispatch so blacklisting and dedup always agree.
pub fn canonical_source_item_fingerprint(item: &SourceItem, fallback_source_kind: &str) -> String {
    let fp_key = if !item.download_url.trim().is_empty() {
        item.download_url.trim()
    } else if !item.external_id.trim().is_empty() {
        item.external_id.trim()
    } else {
        item.title.trim()
    };
    let fp_prefix = if !item.provider.trim().is_empty() {
        item.provider.trim()
    } else if !item.source_kind.trim().is_empty() {
        item.source_kind.trim()
    } else {
        fallback_source_kind.trim()
    };
    make_fingerprint(fp_prefix, fp_key)
}

impl SourceItem {
    /// Convert this rich `SourceItem` into a `CandidateInput` for subscription scoring/dispatch.
    pub fn into_candidate_input(self, fallback_source_kind: &str) -> CandidateInput {
        self.into_candidate_input_for("", fallback_source_kind)
    }

    /// Convert this rich `SourceItem` into a `CandidateInput`, preserving the originating
    /// plugin `source_instance_id` and upstream `external_id`.
    pub fn into_candidate_input_for(
        self,
        source_instance_id: &str,
        fallback_source_kind: &str,
    ) -> CandidateInput {
        let fingerprint = canonical_source_item_fingerprint(&self, fallback_source_kind);
        let sk = if self.source_kind.trim().is_empty() {
            fallback_source_kind.to_owned()
        } else {
            self.source_kind
        };
        let published_at = if self.published_at > 0 {
            chrono::DateTime::from_timestamp(self.published_at, 0)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_default()
        } else {
            String::new()
        };
        CandidateInput {
            fingerprint,
            source_instance_id: source_instance_id.to_owned(),
            source_kind: sk,
            provider: self.provider,
            category: self.category,
            external_id: self.external_id,
            title: self.title,
            subtitle: self.subtitle,
            tmdb_id: self.tmdb_id,
            imdb_id: self.imdb_id,
            douban_id: self.douban_id,
            download_url: self.download_url,
            receive_code: self.receive_code,
            ed2k: self.ed2k,
            info_hash: self.info_hash,
            files_hint: self.files_hint,
            published_at,
            size_bytes: self.size_bytes,
            seeders: self.seeders,
            hit_and_run: self.hit_and_run,
            download_factor: self.download_factor,
            requires_unlock: self.requires_unlock,
            unlock_cost: self.unlock_cost,
            unlocked: self.unlocked,
        }
    }
}

/// Resolved download payload (`.torrent` bytes, `magnet:?`, or cloud share link).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourcePayload {
    /// `"torrent"` | `"magnet"` | `"link"`
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payload_b64: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub magnet: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub receive_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub info_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_name: String,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub cost_points: i32,
    #[serde(default)]
    pub already_unlocked: bool,
}

/// Single diagnostic check item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnoseCheck {
    pub name: String,
    pub ok: bool,
    pub message: String,
}

/// Diagnostic response returned by `ResourceSource::diagnose`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceDiagnoseResult {
    pub ok: bool,
    pub latency_ms: i64,
    pub message: String,
    #[serde(default)]
    pub sample_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<DiagnoseCheck>,
}

/// Generic plugin/source action response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceActionResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub data: serde_json::Value,
}

/// Rich search response including per-channel/fallback warnings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceItemsResponse {
    pub items: Vec<SourceItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[async_trait]
pub trait ResourceSource: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> &str;
    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>>;

    /// Optional passive feed polling (default returns unsupported).
    async fn fetch_feed(&self, _since_unix: i64, _limit: usize) -> Result<SourceItemsResponse> {
        Err(HexError::Unsupported(format!(
            "source {} ({}) does not implement fetch_feed",
            self.id(),
            self.kind()
        )))
    }

    /// Optional rich search returning full `SourceItem` metadata + warnings.
    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let items = self
            .search(query)
            .await?
            .into_iter()
            .map(|c| SourceItem {
                external_id: c.fingerprint,
                source_kind: c.source_kind,
                provider: self.kind().to_owned(),
                title: c.title,
                download_url: c.download_url,
                receive_code: c.receive_code,
                size_bytes: c.size_bytes,
                seeders: c.seeders,
                hit_and_run: c.hit_and_run,
                download_factor: c.download_factor,
                ..Default::default()
            })
            .collect();
        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }

    /// Optional connectivity & health diagnosis.
    async fn diagnose(&self) -> Result<SourceDiagnoseResult> {
        let start = std::time::Instant::now();
        let res = self
            .search(&SearchQuery {
                keyword: "2024".into(),
                ..Default::default()
            })
            .await;
        let latency_ms = start.elapsed().as_millis() as i64;
        match res {
            Ok(items) => Ok(SourceDiagnoseResult {
                ok: true,
                latency_ms,
                message: format!("source {} reachable ({} items)", self.id(), items.len()),
                sample_count: items.len(),
                checks: vec![DiagnoseCheck {
                    name: "search".into(),
                    ok: true,
                    message: format!("{} items", items.len()),
                }],
            }),
            Err(e) => Ok(SourceDiagnoseResult {
                ok: false,
                latency_ms,
                message: e.to_string(),
                sample_count: 0,
                checks: vec![DiagnoseCheck {
                    name: "search".into(),
                    ok: false,
                    message: e.to_string(),
                }],
            }),
        }
    }
}

pub fn make_fingerprint(source_kind: &str, url_or_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(source_kind.as_bytes());
    h.update(b":");
    h.update(url_or_id.trim().as_bytes());
    hex::encode(&h.finalize()[..16])
}

/// Shared helper to configure an HTTP/SOCKS5 proxy and optional insecure TLS on a `reqwest::ClientBuilder`.
pub(crate) fn configure_http_client(
    timeout_secs: u64,
    proxy_url: Option<&str>,
    insecure_tls: bool,
    user_agent: Option<&str>,
    cookie_store: bool,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs.max(5)));
    if cookie_store {
        builder = builder.cookie_store(true);
    }
    if insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(ua) = user_agent
        && !ua.trim().is_empty()
    {
        builder = builder.user_agent(ua.trim());
    }
    if let Some(raw_proxy) = proxy_url {
        let p = raw_proxy.trim();
        if !p.is_empty() {
            match p.to_ascii_lowercase().as_str() {
                "direct" | "none" | "off" => {
                    builder = builder.no_proxy();
                }
                _ => {
                    let proxy = reqwest::Proxy::all(p).map_err(|e| {
                        HexError::InvalidInput(format!("无效代理地址 {p:?}: {e}"))
                    })?;
                    builder = builder.proxy(proxy);
                }
            }
        }
    }
    builder
        .build()
        .map_err(|e| HexError::Network(format!("build http client: {e}")))
}

pub use anime::{AnimeRssConfig, AnimeRssSource, AnimeSite};
pub use bencode::{
    build_probe_file_payload, build_probe_torrent, decode_bencode, encode_bencode,
    extract_magnet_info_hash, normalize_info_hash, parse_torrent_metadata, BencodeValue,
    ProbeTorrentFile, TorrentFileInfo, TorrentMetadata,
};
pub use dian115::{
    dian115_scheduled_actions, Dian115Config, Dian115ScheduledActionSpec, Dian115Source,
    DIAN115_DAILY_SIGNIN_CRON,
};
pub use downloaders::{
    detect_path_mapping, AddTorrentOptions, DownloaderClient, DownloaderFile, DownloaderLimits,
    DownloaderPathCandidate, DownloaderPathDetectResult, DownloaderPeer, DownloaderQueueAction,
    DownloaderReplaceTrackerResult, DownloaderShareLimits, DownloaderStatus, DownloaderTask,
    DownloaderTaskLimits, DownloaderTaskOptions, DownloaderTracker, PathDetectOptions,
    QBittorrentClient, QbittorrentClient, TagUpdateMode, TrackerAction, TransmissionClient,
};
pub use pansou::{PanSouConfig, PanSouSource};
pub use pt::{
    fetch_pt_rss_feed, is_api_key_auth_type, is_api_key_pt_config, parse_pt_rss_xml,
    CustomPtAdapterDef, PtCheckinResult, PtKeepaliveEngine, PtKeepaliveResult, PtRssDiscoverResult,
    PtRssFeedItem, PtSiteKeepaliveSnapshot, PtSource, PtSourceConfig, PtTorznabSource,
};
pub use ptadapter::{
    AdapterCredentials, AdapterDownloadResult, AdapterItem, AdapterPackage, AdapterPreviewResult,
    AdapterProfile, AI_GUIDE_MARKDOWN,
};
pub use ptcatalog::SitePreset;
pub use tg::{
    classify_tg_link, extract_cloud_and_magnet_links, extract_proximity_receive_code,
    extract_tg_html_candidates, parse_tg_channel_html_page, BackfillSnapshot, SyncLatestStatus,
    TgBackfillSnapshot, TgChannelConfig, TgChannelPage, TgChannelSource, TgMtprotoOptions,
    TgRealtimeEventSummary, TgRealtimeMonitor, TgRealtimeSnapshot, TgSyncLatestStatus,
};
pub use tg_index::{
    extract_tg_subtitle_header, is_tg_synopsis_only_match, normalize_channel_key,
    preset_channel_groups, score_tg_search_item, TgChannelCursor, TgCursorUpdate,
    TgFeedRingBuffer, TgHistoryIndex, TgHistorySearchOptions, TgHistoryStats, TgIndexStore,
};
pub use tg_mtproto::{
    decode_session_token, encode_session_token, invoke_with_retry, is_mtproto_server_5xx,
    normalize_tg_proxy_url, parse_channel_target_list, parse_channel_targets,
    parse_mtproto_message, parse_mtproto_messages, parse_single_channel_target,
    retry_delay_for_invocation_error, HexgateMtprotoRetryPolicy, JoinedTgChannel, MtprotoManager,
    NormalizedTgProxy, PrimedChannelsReport, ResolvedTgPeer, SerializableMemorySession,
    TgChannelKind, TgChannelTarget, TgGlobalSearchHit, TgMtprotoPageResult, TgQrAuthManager,
    TgQrAuthResponse, TgQrAuthResult, TgQrAuthStartParams,
};

#[cfg(test)]
mod lib_tests {
    use super::*;

    #[test]
    fn source_item_into_candidate_input_for_preserves_unlock_metadata_and_source_kind() {
        let item = SourceItem {
            external_id: "dian115:901:500".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Dune.2024.2160p".into(),
            download_url: "https://m.dian115.com/s/901".into(),
            published_at: 1_743_508_800,
            requires_unlock: true,
            unlock_cost: 25,
            unlocked: false,
            ..Default::default()
        };
        let cand = item.into_candidate_input_for("dian-inst-1", "dian115");
        assert_eq!(cand.source_instance_id, "dian-inst-1");
        assert_eq!(cand.source_kind, "cloud_share");
        assert_eq!(cand.external_id, "dian115:901:500");
        assert!(cand.requires_unlock);
        assert_eq!(cand.unlock_cost, 25);
        assert!(!cand.unlocked);
        assert!(!cand.published_at.is_empty());

        let fallback = SourceItem {
            external_id: "ext-2".into(),
            source_kind: "   ".into(),
            title: "Fallback".into(),
            ..Default::default()
        };
        let cand2 = fallback.into_candidate_input_for("inst-2", "pansou");
        assert_eq!(cand2.source_kind, "pansou");
        assert!(!cand2.requires_unlock);
        assert_eq!(cand2.unlock_cost, 0);
        assert!(!cand2.unlocked);
    }
}
