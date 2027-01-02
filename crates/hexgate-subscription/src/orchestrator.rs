//! Strict Cloud-First link router & post-delivery closed-loop orchestrator
//! (aligned with Go `pipeline.go`, `pt_orchestrator.go`, `episode_claims.go`, and `upgrade.go`).
//!
//! Guarantees:
//! - Strict link classification (`p115_share`/`ed2k`/`magnet`/`torrent`/`quark_share`/`pan123_share`/`alipan_share`/`baidu_share`/`other_https`)
//!   that NEVER routes third-party cloud shares (Quark/123/Aliyun/Baidu) or arbitrary HTTPS links to 115 offline or qB/TR.
//! - Cloud-First delivery routing honoring `delivery_order` (default: `cloud_share -> hexpool_rapid -> cloud_offline -> pt_upload`).
//! - Complete post-delivery lifecycle:
//!   1. `poll_cloud_offline_attempts`: polls 115 offline -> creates locked `media_pipeline_jobs` -> updates attempt/activity
//!   2. `poll_pt_attempts`: season-pack episode-plan expansion + atomic `download_episode_claims`, cloud-arrival & directory landing brake,
//!      parallel trial swap, seed guard (`cleanup_pending`), hardlink staging & upload handoff -> locked `media_pipeline_jobs`
//!   3. `poll_organizing_wanted`: verifies organizer outputs -> marks wanted fulfilled -> enqueues wash deletion with zero-loss failure rollback
//!   4. `recover_stuck_deliveries`: reclaims stuck `submitting` attempts & orphaned `grabbed` units -> releases claims -> blacklists & writes share skips

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use hexgate_core::{HexError, Result, SubscriptionConfig};
use hexgate_db::{
    DownloadEpisodeClaimInput, MediaItemRow, MediaPipelineJobRow, MediaSeasonRow,
    PendingDeletionRow, ResourceCandidateRow, Store, SubscriptionActivityRow,
    SubscriptionAttemptRow, SubscriptionNoticeRow, SubscriptionRow, SubscriptionWantedItemRow,
    parse_compat_timestamp,
};
use hexgate_organizer::episode_plan::{
    EpisodePlanBuildInput, EpisodePlanFileInput, build_download_episode_plan,
};
use hexgate_organizer::media_context::{LockedMediaContext, MediaOrigin};
use hexgate_organizer::parser::is_video_file;
use serde::{Deserialize, Serialize};

use crate::engine::MediaIdentityMeta;
use crate::identity::{
    CandidateIdentityInput, MediaIdentity, match_candidate_to_pending_units,
    match_prepared_identity, parse_candidate, prepare_media_identity,
};
use crate::ruleset::{
    QualitySnapshot, evaluate_rule_set_for_media, is_rule_upgrade, load_rule_set_by_id,
    snapshot_from_parsed,
};
use crate::scorer::CandidateInput;
use crate::shares::{
    PartFollowupOptions, ShareCacheManager, commit_part_state_on_fulfilled, extract_115_share_code,
    merge_unique_parts, revert_part_followup_state, wanted_unit_keys,
};
use crate::smart::{
    WantedSelectionState, is_smart_upgrade, load_smart_memory, quality_vector, smart_eligible,
    watchable,
};
use crate::upgrade::resolve_wash_target_remote_file_id;

pub const DEFAULT_DELIVERY_ORDER: &[&str] =
    &["cloud_share", "hexpool_rapid", "cloud_offline", "pt_upload"];

/// Canonical episode-claim scope key aligned with Go `EpisodeClaimScopeKey`:
/// `"sub:{subscription_id}:s{season_number}"`.
/// Scoping by `subscription_id` prevents cross-subscription collisions when `tmdb_id == 0`
/// and guarantees season-pack expansion (`claim_season_pack_files`) and dispatch planning
/// (`execute_subscription_dispatch_with_options` / `plan_dispatch`) share the same mutex key.
pub fn episode_claim_scope_key(subscription_id: i64, season_number: i64) -> String {
    format!("sub:{subscription_id}:s{season_number}")
}
pub const DEFAULT_CLOUD_OFFLINE_TIMEOUT_MINS: i64 = 45;
pub const DEFAULT_STUCK_DELIVERY_MINS: i64 = 10;
pub const DEFAULT_TRIAL_MIN_BYTES_GROWTH: i64 = 5 * 1024 * 1024;
pub const DEFAULT_MAX_PT_UPLOAD_RETRIES: i64 = 12;
pub const DEFAULT_PT_CLAIM_TTL_HOURS: i64 = 12;
pub const DEFAULT_WASH_PURGE_DELAY_HOURS: i64 = 24;

const WANTED_STATE_USER_KEY: &str = "__subscription_meta__";

// =============================================================================
// 1. Strict Cloud-First Link Classification & Delivery Routing (FIX P0-13)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceLinkKind {
    P115Share,
    Ed2k,
    Magnet,
    Torrent,
    QuarkShare,
    Pan123Share,
    AlipanShare,
    BaiduShare,
    OtherHttps,
    Unknown,
}

impl ResourceLinkKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::P115Share => "p115_share",
            Self::Ed2k => "ed2k",
            Self::Magnet => "magnet",
            Self::Torrent => "torrent",
            Self::QuarkShare => "quark_share",
            Self::Pan123Share => "pan123_share",
            Self::AlipanShare => "alipan_share",
            Self::BaiduShare => "baidu_share",
            Self::OtherHttps => "other_https",
            Self::Unknown => "unknown",
        }
    }

    /// Cloud provider name when this link is a cloud share URL.
    pub fn cloud_provider(&self) -> Option<&'static str> {
        match self {
            Self::P115Share => Some("115"),
            Self::QuarkShare => Some("quark"),
            Self::Pan123Share => Some("123"),
            Self::AlipanShare => Some("aliyun"),
            Self::BaiduShare => Some("baidu"),
            _ => None,
        }
    }
}

/// Canonicalize a storage ID or provider name (including named 115 accounts like
/// `"115-vip"`, `"115-main"`, `"115_pro"`, `"open115-main"`, `"p115"`, `"115pan"`,
/// or third-party storages like `"quark-1"`, `"123pan-main"`, `"alipan-1"`, `"baidu-1"`)
/// into its canonical cloud provider identifier (`"115"`, `"quark"`, `"123"`, `"aliyun"`, `"baidu"`, ...).
pub fn normalize_storage_provider(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    let has_token = |targets: &[&str]| -> bool {
        if targets.contains(&lower.as_str()) {
            return true;
        }
        lower
            .split(['-', '_', ':', '/', '.', ' '])
            .any(|tok| !tok.is_empty() && targets.contains(&tok))
    };

    if has_token(&["quark", "quarkpan", "quarkdrive"]) {
        return "quark".to_owned();
    }
    if has_token(&["123", "123pan", "pan123", "123cloud"]) {
        return "123".to_owned();
    }
    if has_token(&["aliyun", "alipan", "aliyundrive", "ali"]) {
        return "aliyun".to_owned();
    }
    if has_token(&["baidu", "baidupan", "baiduyun", "baidudisk"]) {
        return "baidu".to_owned();
    }
    if has_token(&["xunlei", "thunder"]) {
        return "xunlei".to_owned();
    }
    if has_token(&["uc", "ucpan", "ucdrive"]) {
        return "uc".to_owned();
    }
    if has_token(&["189", "tianyi", "cloud189"]) {
        return "189".to_owned();
    }
    if has_token(&["pikpak"]) {
        return "pikpak".to_owned();
    }

    if is_115_token_match(&lower) {
        return "115".to_owned();
    }
    lower
}

fn is_115_token_match(lower: &str) -> bool {
    const EXACT_115: &[&str] = &[
        "115", "p115", "open115", "115open", "115pan", "115cdn", "115drive", "115cloud", "dian115",
    ];
    if EXACT_115.contains(&lower) {
        return true;
    }
    for tok in lower.split(['-', '_', ':', '/', '.', ' ']) {
        if tok.is_empty() {
            continue;
        }
        if EXACT_115.contains(&tok) {
            return true;
        }
        // Match compact named accounts like `"115vip"`, `"115main"`, `"vip115"`,
        // while rejecting unrelated numbers such as `"1150"` or `"2115"`.
        if let Some(rest) = tok.strip_prefix("115")
            && rest.chars().next().is_some_and(|c| !c.is_ascii_digit())
        {
            return true;
        }
        if let Some(prefix) = tok.strip_suffix("115")
            && prefix.chars().last().is_some_and(|c| !c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `storage_id_or_provider` refers to a 115 storage account
/// (empty default, literal `"115"`, or named 115 accounts like `"115-vip"`, `"115-main"`, `"open115"`).
pub fn is_115_storage_provider(storage_id_or_provider: &str) -> bool {
    let trimmed = storage_id_or_provider.trim();
    trimmed.is_empty() || normalize_storage_provider(trimmed) == "115"
}

/// Returns `true` when `raw` is a Dian115/MadReel locked reference token or portal URL
/// requiring Phase-2 lazy unlock before obtaining the concrete share/offline link.
pub fn is_locked_dian115_reference(raw: &str) -> bool {
    is_locked_dian115_reference_url(raw)
}

fn is_locked_dian115_reference_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("dian115:")
        || low.starts_with("dian115-res:")
        || low.starts_with("madreel:")
        || low.starts_with("share:")
        || low.starts_with("resource:")
    {
        return true;
    }
    if (low.starts_with("http://") || low.starts_with("https://"))
        && (low.contains("dian115") || low.contains("madreel"))
        && (low.contains("/s/")
            || low.contains("/r/")
            || low.contains("/resource/")
            || low.contains("/resources/"))
    {
        return true;
    }
    false
}

/// Returns `true` for third-party cloud shares (Quark/123/Aliyun/Baidu) that must NEVER be
/// submitted to 115 offline download or PT/BT downloaders (qB/TR).
pub fn is_third_party_cloud_share(kind: ResourceLinkKind) -> bool {
    matches!(
        kind,
        ResourceLinkKind::QuarkShare
            | ResourceLinkKind::Pan123Share
            | ResourceLinkKind::AlipanShare
            | ResourceLinkKind::BaiduShare
    )
}

/// Accurately classifies a resource URL + optional source kind into a strict `ResourceLinkKind`.
pub fn classify_resource_link(url: &str, source_kind: &str) -> ResourceLinkKind {
    let raw = url.trim();
    let lower = raw.to_ascii_lowercase();
    let sk = source_kind.trim().to_ascii_lowercase();

    if lower.starts_with("ed2k://") {
        return ResourceLinkKind::Ed2k;
    }
    if lower.starts_with("magnet:?") {
        return ResourceLinkKind::Magnet;
    }
    if lower.contains("115.com/s/")
        || lower.contains("115cdn.com/s/")
        || lower.contains("anxia.com/s/")
    {
        return ResourceLinkKind::P115Share;
    }
    if is_locked_dian115_reference_url(raw) {
        return match sk.as_str() {
            "magnet" => ResourceLinkKind::Magnet,
            "ed2k" => ResourceLinkKind::Ed2k,
            _ => ResourceLinkKind::P115Share,
        };
    }
    if lower.contains("pan.quark.cn/s/") || lower.contains("quark.cn/s/") {
        return ResourceLinkKind::QuarkShare;
    }
    if lower.contains("123pan.com/s/")
        || lower.contains("123pan.cn/s/")
        || lower.contains("123684.com/s/")
        || lower.contains("123865.com/s/")
        || lower.contains("123865.cn/s/")
        || lower.contains("123912.com/s/")
        || lower.contains("123912.cn/s/")
    {
        return ResourceLinkKind::Pan123Share;
    }
    if lower.contains("alipan.com/s/") || lower.contains("aliyundrive.com/s/") {
        return ResourceLinkKind::AlipanShare;
    }
    if lower.contains("pan.baidu.com/s/") || lower.contains("yun.baidu.com/s/") {
        return ResourceLinkKind::BaiduShare;
    }

    if lower.ends_with(".torrent")
        || lower.contains(".torrent?")
        || lower.contains("passkey=")
        || lower.contains("downhash=")
        || lower.contains("download.php?")
    {
        return ResourceLinkKind::Torrent;
    }

    if lower.starts_with("http://") || lower.starts_with("https://") {
        if matches!(sk.as_str(), "torrent" | "pt") {
            return ResourceLinkKind::Torrent;
        }
        return ResourceLinkKind::OtherHttps;
    }

    match sk.as_str() {
        "ed2k" => ResourceLinkKind::Ed2k,
        "magnet" => ResourceLinkKind::Magnet,
        "torrent" | "pt" => ResourceLinkKind::Torrent,
        _ => ResourceLinkKind::Unknown,
    }
}

fn is_public_anime_bt_source(source_plugin_type: &str, provider: &str) -> bool {
    let pt = source_plugin_type.trim().to_ascii_lowercase();
    if pt == "pt" {
        return false;
    }
    if pt == "anime" {
        return true;
    }
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "mikan" | "nyaa" | "dmhy" | "acgrip" | "anime"
    )
}

fn is_private_pt_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("passkey=") || lower.contains("downhash=") || lower.contains("download.php?")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum DeliveryRoute {
    HexpoolRapid,
    CloudShare { provider: String },
    CloudOffline { offline_url: String },
    PtUpload { download_url: String },
    Blocked { reason: String },
}

impl DeliveryRoute {
    pub fn method_name(&self) -> &'static str {
        match self {
            Self::HexpoolRapid => "hexpool_rapid",
            Self::CloudShare { .. } => "cloud_share",
            Self::CloudOffline { .. } => "cloud_offline",
            Self::PtUpload { .. } => "pt_upload",
            Self::Blocked { .. } => "blocked",
        }
    }

    pub fn is_usable(&self) -> bool {
        !matches!(self, Self::Blocked { .. })
    }

    pub fn is_cloud(&self) -> bool {
        matches!(
            self,
            Self::HexpoolRapid | Self::CloudShare { .. } | Self::CloudOffline { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryCapabilities {
    /// Cloud storage provider (`"115"`, `"quark"`, `"123"`, `"aliyun"`, `"baidu"`) or a named
    /// storage account ID (e.g. `"115-vip"`, `"115-main"`, `"quark-1"`), automatically
    /// canonicalized via [`normalize_storage_provider`] during routing.
    pub storage_provider: String,
    /// Optional concrete storage account / driver name (e.g. `"115-vip"`, `"my-vip-drive"`)
    /// preserved for named-driver dispatch.
    #[serde(default)]
    pub storage_id: String,
    pub supports_share_transfer: bool,
    pub supports_offline_download: bool,
    pub supports_hexpool_rapid: bool,
    pub has_downloader: bool,
    pub allow_paid_lazy_unlock: bool,
    /// Optional per-`source_instance_id` (lowercased) allowlist for paid lazy unlock.
    /// When `Some`, only candidates whose `source_instance_id` is in this set may use paid
    /// lazy unlock; when `None`, falls back to `allow_paid_lazy_unlock`.
    #[serde(default)]
    pub paid_unlock_allowed_instances: Option<HashSet<String>>,
}

impl Default for DeliveryCapabilities {
    fn default() -> Self {
        Self {
            storage_provider: "115".to_owned(),
            storage_id: "115".to_owned(),
            supports_share_transfer: true,
            supports_offline_download: true,
            supports_hexpool_rapid: true,
            has_downloader: true,
            allow_paid_lazy_unlock: true,
            paid_unlock_allowed_instances: None,
        }
    }
}

impl DeliveryCapabilities {
    /// Build delivery capabilities for a concrete storage account (including named 115 accounts
    /// such as `"115-vip"` or `"115-main"`, or a custom-named 115 account paired with
    /// `explicit_provider = Some("115")`).
    pub fn for_storage(storage_id: impl Into<String>, explicit_provider: Option<&str>) -> Self {
        let sid = storage_id.into().trim().to_owned();
        let prov = explicit_provider
            .map(normalize_storage_provider)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let norm = normalize_storage_provider(&sid);
                if norm.is_empty() {
                    "115".to_owned()
                } else {
                    norm
                }
            });
        Self {
            storage_provider: prov,
            storage_id: if sid.is_empty() {
                "115".to_owned()
            } else {
                sid
            },
            ..Self::default()
        }
    }

    /// Canonical storage provider (`"115"`, `"quark"`, `"123"`, `"aliyun"`, `"baidu"`, ...).
    pub fn canonical_provider(&self) -> String {
        let p = normalize_storage_provider(&self.storage_provider);
        if !p.is_empty() {
            p
        } else {
            normalize_storage_provider(&self.storage_id)
        }
    }

    /// Concrete storage/driver ID to dispatch against (`storage_id` when set, else `storage_provider`).
    pub fn effective_storage_id(&self) -> &str {
        let sid = self.storage_id.trim();
        if !sid.is_empty() {
            sid
        } else {
            let sp = self.storage_provider.trim();
            if !sp.is_empty() { sp } else { "115" }
        }
    }

    pub fn with_share_transfer(mut self, enabled: bool) -> Self {
        self.supports_share_transfer = enabled;
        self
    }

    pub fn with_offline_download(mut self, enabled: bool) -> Self {
        self.supports_offline_download = enabled;
        self
    }

    pub fn with_hexpool_rapid(mut self, enabled: bool) -> Self {
        self.supports_hexpool_rapid = enabled;
        self
    }

    pub fn with_downloader(mut self, enabled: bool) -> Self {
        self.has_downloader = enabled;
        self
    }

    pub fn with_paid_lazy_unlock(mut self, enabled: bool) -> Self {
        self.allow_paid_lazy_unlock = enabled;
        self
    }

    pub fn with_paid_unlock_allowed_instances(mut self, allowed: Option<HashSet<String>>) -> Self {
        self.paid_unlock_allowed_instances = allowed.map(|set| {
            set.into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        });
        self
    }

    pub fn allows_paid_unlock_for(&self, source_instance_id: &str) -> bool {
        if let Some(ref allowed) = self.paid_unlock_allowed_instances {
            let sid = source_instance_id.trim().to_ascii_lowercase();
            !sid.is_empty() && allowed.contains(&sid)
        } else {
            self.allow_paid_lazy_unlock
        }
    }
}

/// Resolve the effective `delivery_order`: subscription override -> config default -> `DEFAULT_DELIVERY_ORDER`.
pub fn effective_delivery_order(sub_order: &[String], config_order: &[String]) -> Vec<String> {
    let pick = if !sub_order.is_empty() {
        sub_order
    } else if !config_order.is_empty() {
        config_order
    } else {
        return DEFAULT_DELIVERY_ORDER
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
    };
    let cleaned: Vec<String> = pick
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        DEFAULT_DELIVERY_ORDER
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        cleaned
    }
}

/// Extract normalized uppercase SHA-1 for a HexPool rapid-transfer candidate (from `sha1`,
/// `fingerprint` `"hexpool:<sha1>"`, or `download_url` `"hexpool:<sha1>"`).
pub fn extract_hexpool_sha1(cand: &ResourceCandidateRow) -> Option<String> {
    let direct = cand.sha1.trim();
    if !direct.is_empty() {
        return Some(direct.to_ascii_uppercase());
    }
    for raw in [cand.fingerprint.trim(), cand.download_url.trim()] {
        if let Some(rest) = raw
            .strip_prefix("hexpool:")
            .or_else(|| raw.strip_prefix("HEXPOOL:"))
        {
            let sha = rest.trim();
            if !sha.is_empty() {
                return Some(sha.to_ascii_uppercase());
            }
        }
    }
    None
}

fn extract_magnet_info_hash(url: &str) -> String {
    let lower = url.trim().to_ascii_lowercase();
    let Some(idx) = lower.find("xt=urn:btih:") else {
        return String::new();
    };
    let rest = &lower[idx + "xt=urn:btih:".len()..];
    rest.split(['&', '#', ' ', '\t', '\r', '\n'])
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// Extract normalized cross-source content keys (`info_hash`, magnet `btih`, single-line ED2K
/// hash, `"share:<code_lower>"`, or `"hexpool:<sha1_lower>"`) from a candidate so blacklisting a
/// payload from one source automatically blocks identical payloads from other sources.
///
/// Multi-line offline bundles (containing `\n`) skip URL-level extraction here because individual
/// lines are filtered per-line during offline batch planning so one bad line does not block
/// sibling episodes.
pub fn candidate_blacklist_content_keys(info_hash: &str, download_url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |k: String| {
        if !k.is_empty() && !out.contains(&k) {
            out.push(k);
        }
    };

    let ih_raw = info_hash.trim();
    if !ih_raw.is_empty() && !ih_raw.eq_ignore_ascii_case("queued") {
        let low = ih_raw.to_ascii_lowercase();
        if let Some(code) = low.strip_prefix("share:") {
            let code = code.trim();
            if !code.is_empty() && !code.chars().any(char::is_whitespace) {
                push_unique(format!("share:{code}"));
            }
        } else if let Some(sha) = low.strip_prefix("hexpool:") {
            let sha = sha.trim();
            if !sha.is_empty() && !sha.chars().any(char::is_whitespace) {
                push_unique(format!("hexpool:{sha}"));
            }
        } else if let Some(idx) = low.find("xt=urn:btih:") {
            let btih = low[idx + "xt=urn:btih:".len()..]
                .split(['&', '#', ' ', '\t', '\r', '\n'])
                .next()
                .unwrap_or("")
                .trim();
            if !btih.is_empty() {
                push_unique(btih.to_owned());
            }
        } else if !low.contains('/') && !low.chars().any(char::is_whitespace) && low.len() >= 16 {
            push_unique(low);
        }
    }

    let url = download_url.trim();
    if !url.is_empty() && !url.contains('\n') && !url.contains('\r') {
        let mag = extract_magnet_info_hash(url);
        if !mag.is_empty() {
            push_unique(mag);
        }
        if let Some(ed2k) = crate::offline::extract_ed2k_info_hash(url) {
            push_unique(ed2k.to_ascii_lowercase());
        }
        if let Some(sc) = crate::shares::extract_115_share_code(url) {
            let sc_low = sc.trim().to_ascii_lowercase();
            if !sc_low.is_empty() {
                push_unique(format!("share:{sc_low}"));
            }
        }
        let url_low = url.to_ascii_lowercase();
        if let Some(sha) = url_low.strip_prefix("hexpool:") {
            let sha = sha.trim();
            if !sha.is_empty() && !sha.chars().any(char::is_whitespace) {
                push_unique(format!("hexpool:{sha}"));
            }
        }
    }

    out
}

/// Check whether a candidate is blacklisted either by its own `fingerprint` or by any normalized
/// cross-source content key (`info_hash` / `share_code` / `hexpool` SHA-1).
pub fn is_candidate_blacklisted(
    fingerprint: &str,
    info_hash: &str,
    download_url: &str,
    blacklisted_fps: &HashSet<String>,
    blacklisted_keys: &HashSet<String>,
) -> bool {
    let fp = fingerprint.trim();
    if !fp.is_empty() && blacklisted_fps.contains(fp) {
        return true;
    }
    if blacklisted_keys.is_empty() {
        return false;
    }
    candidate_blacklist_content_keys(info_hash, download_url)
        .iter()
        .any(|k| blacklisted_keys.contains(k))
}

/// Convert a [`CandidateInput`] (used by `SubscriptionEngine` and `execute_subscription_dispatch`)
/// into a [`ResourceCandidateRow`] for strict routing via [`route_candidate_delivery`].
pub fn candidate_input_to_resource_row(input: &CandidateInput) -> ResourceCandidateRow {
    let url = input.download_url.trim();
    let sk = input.source_kind.trim().to_ascii_lowercase();
    let link_kind = classify_resource_link(url, &sk);

    let sha1 = if matches!(sk.as_str(), "hexpool" | "hexpool_rapid") {
        input
            .fingerprint
            .trim()
            .strip_prefix("hexpool:")
            .or_else(|| input.fingerprint.trim().strip_prefix("HEXPOOL:"))
            .or_else(|| url.strip_prefix("hexpool:"))
            .or_else(|| url.strip_prefix("HEXPOOL:"))
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
    } else {
        String::new()
    };

    let ed2k = if !input.ed2k.trim().is_empty() {
        input.ed2k.trim().to_owned()
    } else if link_kind == ResourceLinkKind::Ed2k && url.to_ascii_lowercase().starts_with("ed2k://")
    {
        url.to_owned()
    } else {
        String::new()
    };

    let info_hash = if !input.info_hash.trim().is_empty() {
        input.info_hash.trim().to_ascii_lowercase()
    } else if link_kind == ResourceLinkKind::Magnet {
        extract_magnet_info_hash(url)
    } else {
        String::new()
    };

    let locked_ref = is_locked_dian115_reference_url(url)
        || (url.is_empty() && is_locked_dian115_reference_url(&input.external_id));
    let requires_unlock =
        if input.unlocked && !url.is_empty() && !is_locked_dian115_reference_url(url) {
            false
        } else {
            input.requires_unlock || locked_ref
        };
    let unlock_cost = if requires_unlock && !input.unlocked {
        i64::from(input.unlock_cost.max(0))
    } else {
        0
    };

    let provider = if !input.provider.trim().is_empty() {
        input.provider.trim().to_owned()
    } else if let Some(p) = link_kind.cloud_provider() {
        p.to_owned()
    } else if matches!(sk.as_str(), "hexpool" | "hexpool_rapid") {
        "hexpool".to_owned()
    } else if matches!(sk.as_str(), "115_share" | "dian115")
        || ((locked_ref || requires_unlock) && sk == "cloud_share")
    {
        "115".to_owned()
    } else {
        String::new()
    };

    ResourceCandidateRow {
        fingerprint: input.fingerprint.clone(),
        source_instance_id: input.source_instance_id.clone(),
        source_kind: input.source_kind.clone(),
        provider,
        category: input.category.clone(),
        external_id: input.external_id.clone(),
        title: input.title.clone(),
        subtitle: input.subtitle.clone(),
        download_url: input.download_url.clone(),
        receive_code: input.receive_code.clone(),
        sha1,
        ed2k,
        info_hash,
        imdb_id: input.imdb_id.clone(),
        douban_id: input.douban_id.clone(),
        tmdb_id: input.tmdb_id,
        size_bytes: input.size_bytes,
        seeders: input.seeders.map(|s| s as i64),
        download_factor: input.download_factor,
        hit_and_run: input.hit_and_run,
        published_at: (!input.published_at.trim().is_empty()).then(|| input.published_at.clone()),
        requires_unlock,
        unlock_cost,
        ..Default::default()
    }
}

/// Route a [`CandidateInput`] directly through [`route_candidate_delivery`] honoring
/// `delivery_order`, `hexpool_rapid`, named 115 drivers, and strict external-share / `OtherHttps` blocking.
pub fn route_candidate_input(
    input: &CandidateInput,
    delivery_order: &[String],
    caps: &DeliveryCapabilities,
    source_plugin_type: &str,
) -> (DeliveryRoute, usize) {
    let row = candidate_input_to_resource_row(input);
    route_candidate_delivery(&row, delivery_order, caps, source_plugin_type)
}

/// Standalone PT torrent file selection plan computed from wanted units via Stage 2C
/// `build_download_episode_plan` (for Stage 3D `execute_subscription_dispatch` & PT orchestration).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtFileSelectionPlan {
    pub selected_file_indexes: Vec<i64>,
    pub unselected_file_indexes: Vec<i64>,
    pub matched_wanted_ids: Vec<i64>,
    pub split_package_detected: bool,
    pub selected_by_wanted_id: HashMap<i64, Vec<i64>>,
}

/// Select the exact PT/BT torrent file indexes corresponding to pending wanted units
/// so season packs only download needed episodes (skipping extras, samples, and already-owned episodes).
pub fn select_pt_torrent_files_for_wanted(
    media: &MediaItemRow,
    seasons: &[MediaSeasonRow],
    pending_units: &[SubscriptionWantedItemRow],
    files: &[PtTorrentFile],
) -> Result<PtFileSelectionPlan> {
    let mut season_eps = HashMap::new();
    for s in seasons {
        if s.season_number > 0 && s.episode_count > 0 {
            season_eps.insert(s.season_number as i32, s.episode_count as i32);
        }
    }
    let plan_files: Vec<EpisodePlanFileInput> = files
        .iter()
        .map(|f| EpisodePlanFileInput {
            index: f.index,
            path: f.name.clone(),
            size: f.size,
        })
        .collect();
    let plan = build_download_episode_plan(&EpisodePlanBuildInput {
        plan_key: format!("pt_select:tmdb:{}", media.tmdb_id),
        subscription_id: pending_units.first().map(|u| u.subscription_id),
        attempt_id: None,
        pipeline_job_id: None,
        tmdb_id: media.tmdb_id,
        media_type: media.kind.clone(),
        media_title: media.title.clone(),
        season_hint: pending_units
            .first()
            .map(|u| u.season_number as i32)
            .unwrap_or(0),
        season_episodes: season_eps,
        library_season_offset: 0,
        library_episode_offset: 0,
        files: plan_files,
    })?;

    let mut pending_by_coord: HashMap<(i64, i64), &SubscriptionWantedItemRow> = HashMap::new();
    for u in pending_units {
        pending_by_coord.insert((u.season_number, u.episode_number), u);
    }

    let mut selected_set: HashSet<i64> = HashSet::new();
    let mut selected_by_wanted_id: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut matched_wanted_set: HashSet<i64> = HashSet::new();

    for row in &plan.items {
        if !row.selected {
            continue;
        }
        let coord = if media.kind.eq_ignore_ascii_case("movie") {
            (0, 0)
        } else {
            (row.canonical_season, row.canonical_episode)
        };
        if let Some(u) = pending_by_coord.get(&coord) {
            selected_set.insert(row.file_index);
            matched_wanted_set.insert(u.id);
            selected_by_wanted_id
                .entry(u.id)
                .or_default()
                .push(row.file_index);
        }
    }

    let mut selected_file_indexes: Vec<i64> = selected_set.iter().copied().collect();
    selected_file_indexes.sort_unstable();
    let mut unselected_file_indexes: Vec<i64> = files
        .iter()
        .map(|f| f.index)
        .filter(|idx| !selected_set.contains(idx))
        .collect();
    unselected_file_indexes.sort_unstable();
    unselected_file_indexes.dedup();
    let mut matched_wanted_ids: Vec<i64> = matched_wanted_set.into_iter().collect();
    matched_wanted_ids.sort_unstable();
    for v in selected_by_wanted_id.values_mut() {
        v.sort_unstable();
        v.dedup();
    }

    Ok(PtFileSelectionPlan {
        selected_file_indexes,
        unselected_file_indexes,
        matched_wanted_ids,
        split_package_detected: plan.split_package_detected,
        selected_by_wanted_id,
    })
}

fn extract_torrent_files_from_parsed_json(parsed_json: &str) -> Vec<PtTorrentFile> {
    let trimmed = parsed_json.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    if let Some(arr) = val.get("files").and_then(|v| v.as_array()) {
        let mut out = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    out.push(PtTorrentFile {
                        index: idx as i64,
                        name: s.trim().to_owned(),
                        size: 0,
                        selected: true,
                        progress: 0.0,
                    });
                }
            } else if let Some(obj) = item.as_object() {
                let name = obj
                    .get("name")
                    .or_else(|| obj.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    continue;
                }
                let fidx = obj
                    .get("index")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(idx as i64);
                let size = obj.get("size").and_then(|v| v.as_i64()).unwrap_or(0);
                out.push(PtTorrentFile {
                    index: fidx,
                    name: name.to_owned(),
                    size,
                    selected: true,
                    progress: 0.0,
                });
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(arr) = val.get("files_hint").and_then(|v| v.as_array()) {
        return arr
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                let name = item.as_str()?.trim();
                if name.is_empty() {
                    return None;
                }
                Some(PtTorrentFile {
                    index: idx as i64,
                    name: name.to_owned(),
                    size: 0,
                    selected: true,
                    progress: 0.0,
                })
            })
            .collect();
    }
    Vec::new()
}

/// Strictly routes a candidate honoring Cloud-First `delivery_order` while enforcing hard link safety:
/// - Named 115 accounts (`"115-vip"`, `"115-main"`, `"open115"`, etc.) are canonicalized to `"115"`.
/// - Quark / 123 / Alipan / Baidu share links are NEVER routed to 115 offline or qB/TR!
/// - Arbitrary `other_https` links are NEVER routed to 115 offline or BT downloaders!
/// - Private PT torrents are NEVER routed to 115 offline!
pub fn route_candidate_delivery(
    cand: &ResourceCandidateRow,
    delivery_order: &[String],
    caps: &DeliveryCapabilities,
    source_plugin_type: &str,
) -> (DeliveryRoute, usize) {
    if cand.requires_unlock
        && cand.unlock_cost > 0
        && !caps.allows_paid_unlock_for(&cand.source_instance_id)
    {
        return (
            DeliveryRoute::Blocked {
                reason: "paid_unlock_disallowed".to_owned(),
            },
            usize::MAX,
        );
    }

    let url = cand.download_url.trim();
    let sk = cand.source_kind.trim().to_ascii_lowercase();
    let link_kind = classify_resource_link(url, &sk);
    let storage_prov = caps.canonical_provider();
    let cand_prov = normalize_storage_provider(&cand.provider);
    let hexpool_sha1 = extract_hexpool_sha1(cand);
    let is_hexpool_cand =
        matches!(sk.as_str(), "hexpool" | "hexpool_rapid") && hexpool_sha1.is_some();
    let is_private_pt = source_plugin_type.trim().eq_ignore_ascii_case("pt")
        || sk == "pt"
        || is_private_pt_url(url);
    let is_locked_dian115 = cand.requires_unlock
        && (is_locked_dian115_reference_url(url)
            || is_locked_dian115_reference_url(&cand.external_id)
            || cand.provider.trim().eq_ignore_ascii_case("dian115")
            || sk == "dian115");

    // Hard block: cloud share links whose provider does not match the target storage (or when
    // share transfer is unsupported) MUST NEVER leak to 115 offline or qB/TR!
    if let Some(share_prov) = link_kind.cloud_provider()
        && (!caps.supports_share_transfer
            || (!storage_prov.is_empty() && storage_prov != share_prov))
    {
        return (
            DeliveryRoute::Blocked {
                reason: format!(
                    "unsupported_cloud_share:{}:target_storage={}",
                    link_kind.as_str(),
                    storage_prov
                ),
            },
            usize::MAX,
        );
    }

    // Hard block: arbitrary HTTP/HTTPS links MUST NEVER be sent to 115 offline or BT downloaders.
    if link_kind == ResourceLinkKind::OtherHttps && !is_hexpool_cand && cand.ed2k.trim().is_empty()
    {
        return (
            DeliveryRoute::Blocked {
                reason: "unsupported_other_https_link".to_owned(),
            },
            usize::MAX,
        );
    }

    let default_order: Vec<String> = DEFAULT_DELIVERY_ORDER
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let order: &[String] = if delivery_order.is_empty() {
        &default_order
    } else {
        delivery_order
    };
    let hp_rank = order
        .iter()
        .position(|s| s.trim().eq_ignore_ascii_case("hexpool_rapid"));

    for (rank, step) in order.iter().enumerate() {
        match step.trim().to_ascii_lowercase().as_str() {
            "hexpool_rapid" => {
                if !is_hexpool_cand || !caps.supports_hexpool_rapid {
                    continue;
                }
                // HexPool targets 115 rapid transfers; accept `"hexpool"`/`"hexpool_rapid"`/`""` as `"115"`.
                let effective_hp_prov = if cand_prov.is_empty()
                    || cand_prov == "hexpool"
                    || cand_prov == "hexpool_rapid"
                {
                    "115"
                } else {
                    cand_prov.as_str()
                };
                if !storage_prov.is_empty() && storage_prov != effective_hp_prov {
                    continue;
                }
                return (DeliveryRoute::HexpoolRapid, rank * 2);
            }
            "cloud_share" => {
                let Some(share_prov) = link_kind.cloud_provider().or(
                    if matches!(sk.as_str(), "cloud_share" | "115_share" | "dian115")
                        && cand.requires_unlock
                    {
                        match cand_prov.as_str() {
                            "115" => Some("115"),
                            "quark" => Some("quark"),
                            "123" => Some("123"),
                            "aliyun" => Some("aliyun"),
                            "baidu" => Some("baidu"),
                            "" | "dian115" | "madreel" | "nullbr"
                                if matches!(sk.as_str(), "115_share" | "dian115")
                                    || is_locked_dian115 =>
                            {
                                Some("115")
                            }
                            _ => None,
                        }
                    } else {
                        None
                    },
                ) else {
                    continue;
                };
                if !caps.supports_share_transfer {
                    continue;
                }
                if !storage_prov.is_empty() && storage_prov != share_prov {
                    continue;
                }
                let eff_rank = if cand.requires_unlock && cand.unlock_cost > 0 {
                    if let Some(hr) = hp_rank
                        && hr > rank
                    {
                        hr * 2 + 1
                    } else {
                        rank * 2 + 1
                    }
                } else {
                    rank * 2
                };
                return (
                    DeliveryRoute::CloudShare {
                        provider: share_prov.to_owned(),
                    },
                    eff_rank,
                );
            }
            "cloud_offline" => {
                if !caps.supports_offline_download
                    || is_private_pt
                    || link_kind.cloud_provider().is_some()
                    || (cand.requires_unlock
                        && matches!(sk.as_str(), "cloud_share" | "115_share" | "dian115"))
                {
                    continue;
                }
                let offline_url = match link_kind {
                    ResourceLinkKind::Magnet => {
                        if !url.is_empty() {
                            url.to_owned()
                        } else if !cand.info_hash.trim().is_empty() {
                            format!(
                                "magnet:?xt=urn:btih:{}",
                                cand.info_hash.trim().to_ascii_lowercase()
                            )
                        } else if cand.requires_unlock {
                            cand.external_id.trim().to_owned()
                        } else {
                            continue;
                        }
                    }
                    ResourceLinkKind::Ed2k => {
                        if !cand.ed2k.trim().is_empty() {
                            cand.ed2k.trim().to_owned()
                        } else if !url.is_empty() {
                            url.to_owned()
                        } else if cand.requires_unlock {
                            cand.external_id.trim().to_owned()
                        } else {
                            continue;
                        }
                    }
                    ResourceLinkKind::Torrent => {
                        if is_public_anime_bt_source(source_plugin_type, &cand.provider)
                            && !cand.info_hash.trim().is_empty()
                        {
                            format!(
                                "magnet:?xt=urn:btih:{}",
                                cand.info_hash.trim().to_ascii_lowercase()
                            )
                        } else {
                            continue;
                        }
                    }
                    ResourceLinkKind::OtherHttps => {
                        // NEVER send an arbitrary HTTP(S) URL to cloud offline; only allow explicit ed2k.
                        if !cand.ed2k.trim().is_empty() {
                            cand.ed2k.trim().to_owned()
                        } else {
                            continue;
                        }
                    }
                    _ => {
                        if !cand.ed2k.trim().is_empty() {
                            cand.ed2k.trim().to_owned()
                        } else {
                            continue;
                        }
                    }
                };
                let eff_rank = if cand.requires_unlock && cand.unlock_cost > 0 {
                    rank * 2 + 1
                } else {
                    rank * 2
                };
                return (DeliveryRoute::CloudOffline { offline_url }, eff_rank);
            }
            "pt_upload" => {
                if !caps.has_downloader
                    || link_kind.cloud_provider().is_some()
                    || is_locked_dian115_reference_url(url)
                    || (cand.requires_unlock && url.is_empty() && cand.info_hash.trim().is_empty())
                {
                    continue;
                }
                if !matches!(
                    link_kind,
                    ResourceLinkKind::Torrent | ResourceLinkKind::Magnet
                ) {
                    continue;
                }
                let dl_url = if !url.is_empty() {
                    url.to_owned()
                } else if !cand.info_hash.trim().is_empty() {
                    format!(
                        "magnet:?xt=urn:btih:{}",
                        cand.info_hash.trim().to_ascii_lowercase()
                    )
                } else {
                    continue;
                };
                return (
                    DeliveryRoute::PtUpload {
                        download_url: dl_url,
                    },
                    rank * 2,
                );
            }
            _ => {}
        }
    }

    (
        DeliveryRoute::Blocked {
            reason: format!("no_eligible_route:link={}", link_kind.as_str()),
        },
        usize::MAX,
    )
}

/// Ranked candidate paired with its resolved strict Cloud-First delivery route.
#[derive(Debug, Clone)]
pub struct RoutedCandidate {
    pub candidate: ResourceCandidateRow,
    pub route: DeliveryRoute,
    pub tier_rank: usize,
    pub quality_score: f64,
}

/// Strictly prioritizes usable cloud routes ahead of PT routes according to `delivery_order`.
/// Whenever at least one cloud candidate is available, PT candidates rank strictly behind it.
pub fn rank_cloud_first_candidates(
    candidates: &[(ResourceCandidateRow, f64, String)], // (candidate, quality_score, source_plugin_type)
    delivery_order: &[String],
    caps: &DeliveryCapabilities,
) -> Vec<RoutedCandidate> {
    let mut out = Vec::new();
    for (cand, score, plugin_type) in candidates {
        let (route, tier_rank) = route_candidate_delivery(cand, delivery_order, caps, plugin_type);
        if !route.is_usable() {
            continue;
        }
        out.push(RoutedCandidate {
            candidate: cand.clone(),
            route,
            tier_rank,
            quality_score: *score,
        });
    }
    out.sort_by(|a, b| {
        a.tier_rank
            .cmp(&b.tier_rank)
            .then_with(|| b.quality_score.total_cmp(&a.quality_score))
            .then_with(|| a.candidate.unlock_cost.cmp(&b.candidate.unlock_cost))
            .then_with(|| b.candidate.id.cmp(&a.candidate.id))
    });
    out
}

// =============================================================================
// 2. Post-Delivery Backend Traits (Mockable for Unit Tests & Stage 3 Wiring)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfflineTaskState {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineTaskStatus {
    pub state: OfflineTaskState,
    #[serde(default)]
    pub item_name: String,
    #[serde(default)]
    pub message: String,
}

#[async_trait]
pub trait OfflinePoller: Send + Sync {
    async fn check_cloud_offline(
        &self,
        storage_id: &str,
        task_id: &str,
        remote_path: &str,
    ) -> Result<OfflineTaskStatus>;

    /// Optional hook to snapshot the completed offline directory before launching `media_pipeline_jobs`.
    async fn prepare_offline_snapshot(
        &self,
        _storage_id: &str,
        _task_id: &str,
        _item_name: &str,
        _locked_ctx: &LockedMediaContext,
    ) -> Result<i64> {
        Ok(0)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtTorrentFile {
    pub index: i64,
    pub name: String,
    pub size: i64,
    pub selected: bool,
    pub progress: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtTorrentStatus {
    pub info_hash: String,
    pub state: String,
    pub progress: f64,
    pub downloaded_bytes: i64,
    pub download_speed: i64,
    pub seeding_time_sec: i64,
    pub ratio: f64,
    pub save_path: String,
    pub root_name: String,
    pub files: Vec<PtTorrentFile>,
}

impl PtTorrentStatus {
    pub fn is_completed(&self) -> bool {
        let st = self.state.trim().to_ascii_lowercase();
        // Exclude transient or broken states (`moving`/`checkingUP` -> "checking",
        // `missingFiles`/`error` -> "error", active/queued/stalled downloads) where
        // downloaders may still report `progress == 1.0`.
        if matches!(
            st.as_str(),
            "checking" | "error" | "downloading" | "queued" | "stalled"
        ) {
            return false;
        }
        st == "seeding" || st == "completed" || self.progress >= 0.9999
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingCheckResult {
    pub readable: bool,
    pub local_dir: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtStageUploadRequest {
    pub attempt_id: i64,
    pub storage_id: String,
    pub downloader_id: String,
    pub save_path: String,
    pub stage_dir: String,
    pub selected_file_indexes: Vec<i64>,
    pub files: Vec<PtTorrentFile>,
    pub locked_context: LockedMediaContext,
    pub cleanup_staging: bool,
    #[serde(default)]
    pub overwrite_existing: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtStageUploadOutcome {
    pub remote_path: String,
    pub snapshot_id: i64,
    pub staged_file_count: usize,
    pub used_hardlink: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialTorrentSubmitResult {
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub already_exists: bool,
}

#[async_trait]
pub trait PtDeliveryBackend: Send + Sync {
    async fn get_torrent(
        &self,
        downloader_id: &str,
        info_hash: &str,
        include_files: bool,
    ) -> Result<Option<PtTorrentStatus>>;

    async fn add_trial_torrent(
        &self,
        downloader_id: &str,
        candidate: &ResourceCandidateRow,
        selected_files: &[i64],
        total_files: usize,
    ) -> Result<TrialTorrentSubmitResult>;

    /// Optional pre-submission torrent file inspection so parallel trial replacement can compute
    /// selective file indices before calling `add_trial_torrent`.
    async fn inspect_trial_torrent_files(
        &self,
        _downloader_id: &str,
        _candidate: &ResourceCandidateRow,
    ) -> Result<Vec<PtTorrentFile>> {
        Ok(Vec::new())
    }

    /// Optional post-submission selective file update when torrent files only become available
    /// after adding the torrent (e.g. magnet metadata resolution).
    async fn apply_trial_file_selection(
        &self,
        _downloader_id: &str,
        _info_hash: &str,
        _selected_files: &[i64],
    ) -> Result<()> {
        Ok(())
    }

    async fn delete_tasks(
        &self,
        downloader_id: &str,
        hashes: &[String],
        delete_files: bool,
    ) -> Result<()>;

    async fn check_local_landing_dir(
        &self,
        downloader_id: &str,
        save_path: &str,
    ) -> Result<LandingCheckResult>;

    async fn stage_and_upload(&self, req: &PtStageUploadRequest) -> Result<PtStageUploadOutcome>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PipelineJobInspection {
    /// `"pending"` | `"queued"` | `"running"` | `"succeeded"` | `"done"` | `"failed"` | `"needs_review"` | `"cancelled"`
    pub status: String,
    pub used_organizer: bool,
    pub organized_files: Vec<(i64, i64, String)>, // (season, episode, remote_path)
    #[serde(default)]
    pub error_code: String,
    pub error_message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WashDeletionRequest {
    pub storage_id: String,
    pub old_remote_path: String,
    #[serde(default)]
    pub old_remote_file_id: String,
    pub new_remote_path: String,
    pub reason: String,
}

fn default_true_bool() -> bool {
    true
}

/// Per-unit upgrade/wash metadata for season packs and mixed missing+upgrade batches.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitUpgradeMeta {
    #[serde(default)]
    pub is_upgrade: bool,
    #[serde(default)]
    pub upgrade_from_storage_id: String,
    #[serde(default)]
    pub upgrade_from_file_path: String,
    #[serde(default)]
    pub upgrade_from_quality: Option<QualitySnapshot>,
}

/// Unified dispatch recording payload for [`PostDeliveryOrchestrator::record_delivery_dispatch`].
///
/// Atomically creates the [`SubscriptionAttemptRow`], updates matched [`SubscriptionWantedItemRow`]s
/// and [`WantedSelectionState`], and creates a locked [`MediaPipelineJobRow`] for instant cloud
/// transfers (`cloud_share` / `hexpool_rapid`) so `recover_stuck_deliveries` recognizes active
/// in-flight deliveries and NEVER triggers the 10-minute `grabbed -> wanted` redownload loop.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeliveryDispatchRecordInput {
    pub subscription_id: i64,
    /// Matched `(season_number, episode_number)` pairs (e.g. `[(0, 0)]` for movie).
    #[serde(default)]
    pub units: Vec<(i64, i64)>,
    /// Optional explicit wanted item IDs (merged with `units`).
    #[serde(default)]
    pub wanted_ids: Vec<i64>,
    /// Delivery channel: `"cloud_share"`, `"hexpool_rapid"`, `"cloud_offline"`, `"pt_upload"`
    /// (also accepts `"115_share"`, `"115_offline"`, `"downloader:<id>"`).
    pub delivery_channel: String,
    pub candidate_fingerprint: String,
    #[serde(default)]
    pub candidate_id: Option<i64>,
    #[serde(default)]
    pub candidate_title: String,
    #[serde(default)]
    pub target_storage_id: String,
    #[serde(default)]
    pub downloader_id: String,
    /// Download info_hash (PT/BT) or share code (115 share).
    #[serde(default)]
    pub download_hash: String,
    /// 115 offline task ID (for `cloud_offline`).
    #[serde(default)]
    pub offline_task_id: String,
    /// Cloud inbox/save path.
    #[serde(default)]
    pub remote_path: String,
    /// Local downloader save path (for `pt_upload`).
    #[serde(default)]
    pub save_path: String,
    #[serde(default)]
    pub snapshot_id: i64,
    #[serde(default)]
    pub selected_files: Vec<i64>,
    #[serde(default)]
    pub target_quality: Option<QualitySnapshot>,
    #[serde(default)]
    pub locked_series_key: String,
    #[serde(default)]
    pub is_upgrade: bool,
    #[serde(default)]
    pub upgrade_from_storage_id: String,
    #[serde(default)]
    pub upgrade_from_file_path: String,
    #[serde(default)]
    pub upgrade_from_quality: Option<QualitySnapshot>,
    /// Per-wanted-unit upgrade metadata keyed by `wanted.id`. When non-empty, only units present
    /// with `is_upgrade == true` receive wash/upgrade metadata so missing units in mixed batches
    /// are never polluted and multi-episode upgrades preserve their own old file paths/qualities.
    #[serde(default)]
    pub per_unit_upgrade: HashMap<i64, UnitUpgradeMeta>,
    /// Whether this delivery task was created by Hexgate (`None` defaults to `true`).
    /// Set to `Some(false)` when the torrent already existed in the downloader to avoid deleting
    /// pre-existing user seeds.
    #[serde(default)]
    pub owned_by_hexgate: Option<bool>,
    #[serde(default)]
    pub active_part_nums: Vec<i32>,
    #[serde(default)]
    pub part_followup_pending: bool,
    /// Per-wanted-unit part-followup flag keyed by `wanted.id`. When non-empty, overrides the
    /// batch-level `part_followup_pending` flag per unit so mixed batches containing both
    /// variety part-followup units and upgrade units preserve `overwrite_existing` for upgrades.
    #[serde(default)]
    pub per_unit_part_followup: HashMap<i64, bool>,
    /// Create a locked [`MediaPipelineJobRow`] immediately for instant cloud transfers (`cloud_share` / `hexpool_rapid`).
    #[serde(default = "default_true_bool")]
    pub create_pipeline_job_for_cloud: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeliveryDispatchRecordResult {
    pub attempt_id: i64,
    pub pipeline_job_id: Option<i64>,
    pub delivery_method: String,
    pub attempt_status: String,
    pub wanted_status: String,
    pub updated_wanted_ids: Vec<i64>,
}

#[async_trait]
pub trait WashCleanupBackend: Send + Sync {
    async fn inspect_pipeline_job(&self, pipeline_job_id: i64) -> Result<PipelineJobInspection>;
    async fn enqueue_wash_deletion(&self, req: &WashDeletionRequest) -> Result<i64>;
}

// =============================================================================
// 3. Reports & Persisted Wanted Selection State Helpers
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OfflinePollReport {
    pub checked: usize,
    pub completed: usize,
    pub timed_out_or_failed: usize,
    pub pipeline_jobs_created: Vec<i64>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtPollReport {
    pub checked_attempts: usize,
    pub cloud_landing_braked: usize,
    pub dir_landing_braked: usize,
    pub trial_started: usize,
    pub trial_promoted: usize,
    pub trial_failed: usize,
    pub stalled_fallback: usize,
    pub staged_uploaded: usize,
    pub seed_cleaned: usize,
    pub pipeline_jobs_created: Vec<i64>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrganizingPollReport {
    pub checked: usize,
    pub fulfilled: usize,
    pub wash_deletions_enqueued: usize,
    pub wash_reverted: usize,
    pub normal_reverted: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StuckRecoveryReport {
    pub expired_claims_released: u64,
    pub stuck_attempts_recovered: usize,
    pub orphaned_grabbed_recovered: usize,
    pub share_skips_recorded: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeasonPackClaimResult {
    pub acquired_claim_ids: Vec<i64>,
    pub claimed_wanted_ids: Vec<i64>,
    pub selected_file_indexes: Vec<i64>,
    pub conflict_count: usize,
    pub split_package_detected: bool,
}

pub async fn save_wanted_selection_state(
    store: &Store,
    wanted_id: i64,
    state: Option<&WantedSelectionState>,
) -> Result<()> {
    let key = format!("wanted:{wanted_id}:state");
    match state {
        Some(st) if !st.is_effectively_empty() => {
            let json = serde_json::to_string(st)
                .map_err(|e| HexError::Other(format!("encode wanted selection state: {e}")))?;
            store
                .put_user_preference(WANTED_STATE_USER_KEY, &key, &json)
                .await
        }
        _ => {
            let _ = store
                .delete_user_preference(WANTED_STATE_USER_KEY, &key)
                .await?;
            Ok(())
        }
    }
}

pub async fn load_wanted_selection_state(
    store: &Store,
    wanted_id: i64,
) -> Result<Option<WantedSelectionState>> {
    let key = format!("wanted:{wanted_id}:state");
    let Some(row) = store
        .get_user_preference(WANTED_STATE_USER_KEY, &key)
        .await?
    else {
        return Ok(None);
    };
    let parsed: WantedSelectionState = serde_json::from_str(&row.value_json).unwrap_or_default();
    if parsed.is_effectively_empty() {
        Ok(None)
    } else {
        Ok(Some(parsed))
    }
}

pub async fn load_wanted_selection_states_batch(
    store: &Store,
    wanted_ids: &[i64],
) -> Result<HashMap<i64, WantedSelectionState>> {
    let mut out = HashMap::new();
    if wanted_ids.is_empty() {
        return Ok(out);
    }
    let keys: Vec<String> = wanted_ids
        .iter()
        .map(|id| format!("wanted:{id}:state"))
        .collect();
    let rows = store
        .list_user_preferences_by_keys(WANTED_STATE_USER_KEY, &keys)
        .await?;
    for &id in wanted_ids {
        let key = format!("wanted:{id}:state");
        if let Some(row) = rows.get(&key) {
            let parsed: WantedSelectionState =
                serde_json::from_str(&row.value_json).unwrap_or_default();
            if !parsed.is_effectively_empty() {
                out.insert(id, parsed);
            }
        }
    }
    Ok(out)
}

// =============================================================================
// 4. Full Post-Delivery Closed-Loop Orchestrator
// =============================================================================

#[derive(Clone)]
pub struct PostDeliveryOrchestrator {
    store: Store,
    config: SubscriptionConfig,
}

impl PostDeliveryOrchestrator {
    pub fn new(store: Store, config: SubscriptionConfig) -> Self {
        Self { store, config }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Builds an authoritative `LockedMediaContext` (Stage 2C) for post-delivery `media_pipeline_jobs`.
    pub fn build_locked_media_context(
        &self,
        sub: &SubscriptionRow,
        media: &MediaItemRow,
        units: &[SubscriptionWantedItemRow],
    ) -> LockedMediaContext {
        let mut ctx = LockedMediaContext::locked(&media.kind, media.tmdb_id, &media.title)
            .with_year(media.year as i32);
        ctx.origin = MediaOrigin::Subscription;
        ctx.subscription_id = sub.id;
        ctx.original_title = media.original_title.clone();
        ctx.correlation_id = format!("sub-{}-tmdb-{}", sub.id, media.tmdb_id);
        if media.kind.eq_ignore_ascii_case("tv") && !units.is_empty() {
            let seasons: HashSet<i64> = units.iter().map(|u| u.season_number).collect();
            if seasons.len() == 1 {
                let s = *seasons.iter().next().unwrap() as i32;
                ctx.season_number = Some(s);
                let min_ep = units.iter().map(|u| u.episode_number).min().unwrap_or(0) as i32;
                let max_ep = units.iter().map(|u| u.episode_number).max().unwrap_or(0) as i32;
                if min_ep > 0 && max_ep >= min_ep {
                    ctx.start_episode_number = min_ep;
                    ctx.total_episode_count = max_ep - min_ep + 1;
                }
            }
        }
        ctx
    }

    async fn create_locked_pipeline_job(
        &self,
        sub: &SubscriptionRow,
        attempt_id: i64,
        ctx: &LockedMediaContext,
        snapshot_id: i64,
        overwrite_existing: bool,
    ) -> Result<i64> {
        ctx.validate()?;
        let corr_id = if attempt_id > 0 {
            format!("sub-{}-att-{}-tmdb-{}", sub.id, attempt_id, ctx.tmdb_id)
        } else {
            format!(
                "sub-{}-tmdb-{}-{}",
                sub.id,
                ctx.tmdb_id,
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            )
        };
        let snapshot_missing = snapshot_id <= 0;
        let job = MediaPipelineJobRow {
            id: 0,
            correlation_id: corr_id,
            identity_mode: "locked".into(),
            origin: "subscription".into(),
            subscription_id: sub.id,
            media_request_id: 0,
            media_type: ctx.media_type.clone(),
            tmdb_id: ctx.tmdb_id,
            canonical_title: ctx.canonical_title.clone(),
            original_title: ctx.original_title.clone(),
            media_year: i64::from(ctx.year.unwrap_or(0)),
            season_number: ctx.season_number.map(i64::from),
            start_episode_number: i64::from(ctx.start_episode_number),
            total_episode_count: i64::from(ctx.total_episode_count),
            organizer_task_index: sub.organizer_task_index.unwrap_or(-1),
            strm_task_indexes_json: if sub.strm_task_indexes_json.trim().is_empty() {
                "[]".into()
            } else {
                sub.strm_task_indexes_json.clone()
            },
            auto_organize: true,
            auto_generate_strm: true,
            overwrite_existing,
            snapshot_id,
            stage: "organize".into(),
            status: if snapshot_missing {
                "needs_review".into()
            } else {
                "pending".into()
            },
            error_code: if snapshot_missing {
                "SNAPSHOT_MISSING".into()
            } else {
                String::new()
            },
            error_message: if snapshot_missing {
                "锁定身份整理流水线缺少有效资源快照，已转入人工复核".into()
            } else {
                String::new()
            },
            attempts: 0,
            last_attempt_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let job_id = self.store.create_media_pipeline_job(&job).await?;
        if snapshot_id > 0 {
            let _ = self
                .store
                .bind_share_transfer_snapshot_pipeline(snapshot_id, job_id)
                .await;
        }
        Ok(job_id)
    }

    /// Normalize caller delivery channel labels (`115_share`, `115_offline`, `downloader:qb1`, etc.)
    /// into canonical orchestrator methods (`cloud_share`, `hexpool_rapid`, `cloud_offline`, `pt_upload`).
    fn normalize_delivery_channel(raw: &str) -> (String, Option<String>) {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(dl_id) = trimmed
            .strip_prefix("downloader:")
            .or_else(|| trimmed.strip_prefix("DOWNLOADER:"))
        {
            return (
                "pt_upload".to_owned(),
                (!dl_id.trim().is_empty()).then(|| dl_id.trim().to_owned()),
            );
        }
        let method = match lower.as_str() {
            "115_share" | "cloud_share" | "pinned_share" | "share" => "cloud_share",
            "hexpool" | "hexpool_rapid" => "hexpool_rapid",
            "115_offline" | "cloud_offline" | "offline" => "cloud_offline",
            "pt_upload" | "pt" | "torrent" | "downloader" => "pt_upload",
            _ => {
                if lower.contains("share") {
                    "cloud_share"
                } else if lower.contains("offline") {
                    "cloud_offline"
                } else if lower.contains("hexpool") {
                    "hexpool_rapid"
                } else {
                    "pt_upload"
                }
            }
        };
        (method.to_owned(), None)
    }

    /// Atomically record a successful delivery dispatch across `subscription_attempts`,
    /// `subscription_wanted_items`, `WantedSelectionState`, and (for instant cloud transfers)
    /// `media_pipeline_jobs`.
    ///
    /// This closes the post-delivery loop so:
    /// - `cloud_share` / `hexpool_rapid` immediately queues a locked `MediaPipelineJobRow` and moves wanted items to `"organizing"`,
    /// - `cloud_offline` creates an `"active"` attempt tracked by `poll_cloud_offline_attempts`,
    /// - `pt_upload` creates an `"active"` attempt tracked by `poll_pt_attempts`,
    /// - `recover_stuck_deliveries` sees the active in-flight attempt/pipeline and NEVER resets active grabbed items every 10 minutes!
    pub async fn record_delivery_dispatch(
        &self,
        input: &DeliveryDispatchRecordInput,
        now: DateTime<Utc>,
    ) -> Result<DeliveryDispatchRecordResult> {
        let sub = self
            .store
            .get_subscription(input.subscription_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("subscription {} not found", input.subscription_id))
            })?;
        let media = self
            .store
            .get_media_item(sub.media_item_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("media_item {} not found", sub.media_item_id))
            })?;

        let (delivery_method, extracted_dl_id) =
            Self::normalize_delivery_channel(&input.delivery_channel);
        let target_storage = if !input.target_storage_id.trim().is_empty() {
            input.target_storage_id.trim().to_owned()
        } else if !sub.target_storage_id.trim().is_empty() {
            sub.target_storage_id.trim().to_owned()
        } else {
            "115".to_owned()
        };
        let downloader_id = if !input.downloader_id.trim().is_empty() {
            input.downloader_id.trim().to_owned()
        } else if let Some(dl) = extracted_dl_id {
            dl
        } else {
            sub.downloader_id.trim().to_owned()
        };

        let all_wanted = self.store.list_wanted_items(sub.id).await?;
        let wanted_id_set: HashSet<i64> = input.wanted_ids.iter().copied().collect();
        let coord_set: HashSet<(i64, i64)> = input.units.iter().copied().collect();
        let mut matched_units: Vec<SubscriptionWantedItemRow> = all_wanted
            .into_iter()
            .filter(|w| {
                wanted_id_set.contains(&w.id)
                    || coord_set.contains(&(w.season_number, w.episode_number))
            })
            .collect();
        matched_units.sort_by_key(|w| (w.season_number, w.episode_number, w.id));

        let unit_ids: Vec<i64> = matched_units.iter().map(|w| w.id).collect();
        let quality_json = input
            .target_quality
            .as_ref()
            .and_then(|q| serde_json::to_string(q).ok())
            .unwrap_or_else(|| "{}".to_owned());
        let units_json = serde_json::to_string(&unit_ids).unwrap_or_else(|_| "[]".to_owned());
        let selected_files_json =
            serde_json::to_string(&input.selected_files).unwrap_or_else(|_| "[]".to_owned());

        let is_instant_cloud = matches!(delivery_method.as_str(), "cloud_share" | "hexpool_rapid");
        let tracking_hash = if !input.download_hash.trim().is_empty() {
            input.download_hash.trim().to_owned()
        } else {
            input.offline_task_id.trim().to_owned()
        };
        let offline_task_id = if delivery_method == "cloud_offline" {
            if !input.offline_task_id.trim().is_empty() {
                input.offline_task_id.trim().to_owned()
            } else {
                input.download_hash.trim().to_owned()
            }
        } else {
            input.offline_task_id.trim().to_owned()
        };
        let info_hash = if delivery_method == "pt_upload" {
            input.download_hash.trim().to_ascii_lowercase()
        } else {
            String::new()
        };

        let fp_trimmed = input.candidate_fingerprint.trim().to_owned();
        let resolved_candidate_id = match input.candidate_id {
            Some(id) if id > 0 => Some(id),
            _ if !fp_trimmed.is_empty() => self
                .store
                .get_resource_candidate_by_fingerprint(&fp_trimmed)
                .await
                .ok()
                .flatten()
                .map(|c| c.id),
            _ => None,
        };

        let attempt_id = self
            .store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub.id,
                candidate_id: resolved_candidate_id,
                candidate_fingerprint: fp_trimmed,
                units_json,
                delivery_method: delivery_method.clone(),
                owned_by_hexgate: input.owned_by_hexgate.unwrap_or(true),
                target_storage_id: target_storage.clone(),
                downloader_id: downloader_id.clone(),
                info_hash: info_hash.clone(),
                offline_task_id: offline_task_id.clone(),
                save_path: input.save_path.trim().to_owned(),
                selected_files_json,
                stage_local_path: String::new(),
                remote_path: input.remote_path.trim().to_owned(),
                pipeline_job_id: None,
                status: "active".into(),
                quality_json,
                ..Default::default()
            })
            .await?;

        // Bind any active `download_episode_claims` rows (whether created by `try_claim_episode`
        // or `acquire_episode_claims_batch`) to `attempt_id` immediately so failure/reselect/wash
        // release paths (`release_episode_claims_by_attempt`) can accurately delete them.
        let claim_task_id = if !tracking_hash.is_empty() {
            tracking_hash.as_str()
        } else {
            input.candidate_fingerprint.trim()
        };
        self.bind_existing_episode_claims_to_attempt(
            sub.id,
            &media,
            &matched_units,
            attempt_id,
            claim_task_id,
        )
        .await?;

        let resolve_unit_upgrade =
            |wanted_id: i64| -> (bool, &str, &str, Option<&QualitySnapshot>) {
                if !input.per_unit_upgrade.is_empty() {
                    match input.per_unit_upgrade.get(&wanted_id) {
                        Some(meta) if meta.is_upgrade => (
                            true,
                            meta.upgrade_from_storage_id.as_str(),
                            meta.upgrade_from_file_path.as_str(),
                            meta.upgrade_from_quality.as_ref(),
                        ),
                        _ => (false, "", "", None),
                    }
                } else if input.is_upgrade {
                    (
                        true,
                        input.upgrade_from_storage_id.as_str(),
                        input.upgrade_from_file_path.as_str(),
                        input.upgrade_from_quality.as_ref(),
                    )
                } else {
                    (false, "", "", None)
                }
            };

        let mut prev_sels: Vec<WantedSelectionState> = Vec::with_capacity(matched_units.len());
        for u in &matched_units {
            let prev_sel = load_wanted_selection_state(&self.store, u.id)
                .await?
                .unwrap_or_default();
            prev_sels.push(prev_sel);
        }

        let resolve_unit_followup = |wanted_id: i64, prev_sel: &WantedSelectionState| -> bool {
            if !input.per_unit_part_followup.is_empty() {
                input
                    .per_unit_part_followup
                    .get(&wanted_id)
                    .copied()
                    .unwrap_or(false)
            } else if input.part_followup_pending || !input.active_part_nums.is_empty() {
                input.part_followup_pending
            } else {
                prev_sel.part_followup_pending
            }
        };

        let batch_has_non_followup_upgrade =
            if matched_units.is_empty() && input.per_unit_upgrade.is_empty() {
                input.is_upgrade && !input.part_followup_pending
            } else {
                matched_units
                    .iter()
                    .zip(prev_sels.iter())
                    .any(|(u, prev_sel)| {
                        let (unit_is_upgrade, _, _, _) = resolve_unit_upgrade(u.id);
                        let unit_followup = resolve_unit_followup(u.id, prev_sel);
                        unit_is_upgrade && !unit_followup
                    })
            };

        let mut pipeline_job_id: Option<i64> = None;
        let mut attempt_status = "active".to_owned();
        if is_instant_cloud && input.create_pipeline_job_for_cloud {
            let locked_ctx = self.build_locked_media_context(&sub, &media, &matched_units);
            let overwrite = batch_has_non_followup_upgrade;
            let job_id = self
                .create_locked_pipeline_job(
                    &sub,
                    attempt_id,
                    &locked_ctx,
                    input.snapshot_id,
                    overwrite,
                )
                .await?;
            pipeline_job_id = Some(job_id);
            attempt_status = "imported".to_owned();
            if let Some(mut att) = self.store.get_subscription_attempt(attempt_id).await? {
                att.status = attempt_status.clone();
                att.pipeline_job_id = Some(job_id);
                self.store.save_subscription_attempt(&att).await?;
            }
        }

        let wanted_status = if pipeline_job_id.is_some() {
            "organizing".to_owned()
        } else {
            "grabbed".to_owned()
        };
        let now_iso = now.to_rfc3339();
        let active_marker = if !tracking_hash.is_empty() {
            tracking_hash.clone()
        } else {
            input.candidate_fingerprint.trim().to_owned()
        };

        for (mut u, prev_sel) in matched_units.into_iter().zip(prev_sels) {
            let (unit_is_upgrade, unit_from_storage, unit_from_path, unit_from_quality) =
                resolve_unit_upgrade(u.id);
            let unit_followup = resolve_unit_followup(u.id, &prev_sel);
            let prev_path = u.current_file_path.clone();
            let prev_storage = u.current_storage_id.clone();

            u.status = wanted_status.clone();
            u.active_info_hash = active_marker.clone();
            u.current_storage_id = target_storage.clone();
            if !input.remote_path.trim().is_empty() && !unit_is_upgrade && !unit_followup {
                u.current_file_path = input.remote_path.trim().to_owned();
            }
            u.search_attempts += 1;
            if u.grabbed_at.is_none() {
                u.grabbed_at = Some(now_iso.clone());
            }
            self.store.upsert_wanted_item(&u).await?;
            if wanted_status == "grabbed" {
                let _ = self
                    .store
                    .mark_wanted_item_grabbed(
                        sub.id,
                        u.season_number,
                        u.episode_number,
                        &active_marker,
                    )
                    .await;
            }

            let mut next_sel = prev_sel;
            next_sel.phase.clear();
            next_sel.anchor_at = None;
            next_sel.wait_until = None;
            next_sel.expected_import_at = None;
            next_sel.prediction = None;
            next_sel.active_attempt_id = Some(attempt_id);
            next_sel.pipeline_job_id = pipeline_job_id;
            if !input.locked_series_key.trim().is_empty() {
                next_sel.locked_series_key = input.locked_series_key.trim().to_owned();
            }
            if unit_is_upgrade {
                next_sel.upgrade_pending = true;
                next_sel.upgrade_from_storage_id = if !unit_from_storage.trim().is_empty() {
                    unit_from_storage.trim().to_owned()
                } else if !prev_storage.trim().is_empty() {
                    prev_storage
                } else {
                    target_storage.clone()
                };
                next_sel.upgrade_from_file_path = if !unit_from_path.trim().is_empty() {
                    unit_from_path.trim().to_owned()
                } else {
                    prev_path
                };
                if let Some(q) = unit_from_quality {
                    next_sel.upgrade_from_quality = Some(q.clone());
                } else if next_sel.upgrade_from_quality.is_none() {
                    next_sel.upgrade_from_quality = next_sel.current_quality.clone();
                }
                next_sel.upgrade_target_quality = input.target_quality.clone();
            } else if input.target_quality.is_some() && next_sel.current_quality.is_none() {
                next_sel.current_quality = input.target_quality.clone();
            }
            if !input.per_unit_part_followup.is_empty() {
                next_sel.part_followup_pending = unit_followup;
                if unit_followup && !input.active_part_nums.is_empty() {
                    next_sel.active_part_nums =
                        merge_unique_parts(&next_sel.active_part_nums, &input.active_part_nums);
                }
            } else if input.part_followup_pending || !input.active_part_nums.is_empty() {
                next_sel.part_followup_pending = input.part_followup_pending;
                next_sel.active_part_nums =
                    merge_unique_parts(&next_sel.active_part_nums, &input.active_part_nums);
            }
            save_wanted_selection_state(&self.store, u.id, Some(&next_sel)).await?;
        }

        let summary = if let Some(jid) = pipeline_job_id {
            format!(
                "已通过 {} 投递 {} 个单元（尝试 #{}，整理流水线 #{}）",
                delivery_method,
                unit_ids.len(),
                attempt_id,
                jid
            )
        } else {
            format!(
                "已通过 {} 投递 {} 个单元（尝试 #{}，追踪中）",
                delivery_method,
                unit_ids.len(),
                attempt_id
            )
        };
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: sub.id,
                event_type: "delivery_dispatched".into(),
                summary,
                ..Default::default()
            })
            .await;

        Ok(DeliveryDispatchRecordResult {
            attempt_id,
            pipeline_job_id,
            delivery_method,
            attempt_status,
            wanted_status,
            updated_wanted_ids: unit_ids,
        })
    }

    /// Expands a season pack torrent via Stage 2C `build_download_episode_plan` and atomically
    /// acquires episode claims via Stage 1B `acquire_episode_claims_batch` + `bind_episode_claims_attempt`.
    #[allow(clippy::too_many_arguments)]
    pub async fn expand_and_claim_season_pack(
        &self,
        sub: &SubscriptionRow,
        media: &MediaItemRow,
        seasons: &[MediaSeasonRow],
        pending_units: &[SubscriptionWantedItemRow],
        files: &[PtTorrentFile],
        attempt_id: i64,
        info_hash: &str,
        all_or_nothing: bool,
    ) -> Result<SeasonPackClaimResult> {
        let mut season_eps = HashMap::new();
        for s in seasons {
            if s.season_number > 0 && s.episode_count > 0 {
                season_eps.insert(s.season_number as i32, s.episode_count as i32);
            }
        }
        let plan_files: Vec<EpisodePlanFileInput> = files
            .iter()
            .map(|f| EpisodePlanFileInput {
                index: f.index,
                path: f.name.clone(),
                size: f.size,
            })
            .collect();
        let plan = build_download_episode_plan(&EpisodePlanBuildInput {
            plan_key: format!("sub:{}:att:{attempt_id}", sub.id),
            subscription_id: Some(sub.id),
            attempt_id: (attempt_id > 0).then_some(attempt_id),
            pipeline_job_id: None,
            tmdb_id: media.tmdb_id,
            media_type: media.kind.clone(),
            media_title: media.title.clone(),
            season_hint: pending_units
                .first()
                .map(|u| u.season_number as i32)
                .unwrap_or(0),
            season_episodes: season_eps,
            library_season_offset: 0,
            library_episode_offset: 0,
            files: plan_files,
        })?;

        let mut pending_by_coord: HashMap<(i64, i64), &SubscriptionWantedItemRow> = HashMap::new();
        for u in pending_units {
            pending_by_coord.insert((u.season_number, u.episode_number), u);
        }

        let expires_at =
            (Utc::now() + ChronoDuration::hours(DEFAULT_PT_CLAIM_TTL_HOURS)).to_rfc3339();
        let mut claim_inputs = Vec::new();
        let mut selected_by_wanted: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut seen_wanted = HashSet::new();

        for row in &plan.items {
            if !row.selected {
                continue;
            }
            let coord = if media.kind.eq_ignore_ascii_case("movie") {
                (0, 0)
            } else {
                (row.canonical_season, row.canonical_episode)
            };
            if let Some(u) = pending_by_coord.get(&coord) {
                selected_by_wanted
                    .entry(u.id)
                    .or_default()
                    .push(row.file_index);
                if seen_wanted.insert(u.id) {
                    claim_inputs.push(DownloadEpisodeClaimInput {
                        scope_key: episode_claim_scope_key(sub.id, u.season_number),
                        episode: u.episode_number,
                        subscription_id: sub.id,
                        wanted_item_id: Some(u.id),
                        attempt_id: (attempt_id > 0).then_some(attempt_id),
                        task_id: info_hash.to_owned(),
                        source_type: "pt_upload".into(),
                        owner: format!("sub-{}/pt_upload", sub.id),
                        expires_at: Some(expires_at.clone()),
                    });
                }
            }
        }

        if claim_inputs.is_empty() {
            return Ok(SeasonPackClaimResult {
                split_package_detected: plan.split_package_detected,
                ..Default::default()
            });
        }

        let (acquired, conflicts) = self
            .store
            .acquire_episode_claims_batch(&claim_inputs, all_or_nothing)
            .await?;

        let mut acquired_ids = Vec::with_capacity(acquired.len());
        let mut claimed_wanted = Vec::new();
        let mut selected_files = Vec::new();
        for c in &acquired {
            acquired_ids.push(c.id);
            if let Some(u) = pending_units.iter().find(|u| {
                episode_claim_scope_key(sub.id, u.season_number) == c.scope_key
                    && u.episode_number == c.episode
            }) {
                claimed_wanted.push(u.id);
                if let Some(fids) = selected_by_wanted.get(&u.id) {
                    selected_files.extend(fids.iter().copied());
                }
            }
        }
        selected_files.sort_unstable();
        selected_files.dedup();

        if attempt_id > 0 && !acquired_ids.is_empty() {
            self.store
                .bind_episode_claims_attempt(&acquired_ids, attempt_id, info_hash)
                .await?;
        }
        if !conflicts.is_empty() {
            let _ = self
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: sub.id,
                    event_type: "episode_claim_conflict".into(),
                    dedupe_key: format!("claim_conflict:{}:pt_upload:{}", sub.id, conflicts.len()),
                    summary: format!(
                        "季包原子占坑拦截 {} 集并发重复下载（通道：pt_upload）",
                        conflicts.len()
                    ),
                    ..Default::default()
                })
                .await;
        }

        Ok(SeasonPackClaimResult {
            acquired_claim_ids: acquired_ids,
            claimed_wanted_ids: claimed_wanted,
            selected_file_indexes: selected_files,
            conflict_count: conflicts.len(),
            split_package_detected: plan.split_package_detected,
        })
    }

    // -------------------------------------------------------------------------
    // Poll 1: Cloud Offline Attempts (115 offline -> Locked MediaPipelineJob)
    // -------------------------------------------------------------------------

    pub async fn poll_cloud_offline_attempts(
        &self,
        poller: &dyn OfflinePoller,
        now: DateTime<Utc>,
    ) -> Result<OfflinePollReport> {
        let mut report = OfflinePollReport::default();
        let attempts = self
            .store
            .list_active_attempts_by_method(Some("cloud_offline"))
            .await?;
        let timeout_mins = if self.config.cloud_offline_timeout_minutes > 0 {
            self.config.cloud_offline_timeout_minutes as i64
        } else {
            DEFAULT_CLOUD_OFFLINE_TIMEOUT_MINS
        };
        let timeout_dur = ChronoDuration::minutes(timeout_mins);

        for mut att in attempts {
            let Some(sub) = self.store.get_subscription(att.subscription_id).await? else {
                continue;
            };
            if sub.status == "paused" {
                continue;
            }
            report.checked += 1;

            let unit_ids: Vec<i64> = serde_json::from_str(&att.units_json).unwrap_or_default();
            let check = poller
                .check_cloud_offline(
                    &att.target_storage_id,
                    &att.offline_task_id,
                    &att.remote_path,
                )
                .await;

            match check {
                Ok(st) if st.state == OfflineTaskState::Completed => {
                    let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
                        continue;
                    };
                    let units = self.load_wanted_by_ids(&unit_ids).await?;
                    // Filter out units already fulfilled (e.g. via concurrent share/reconcile)
                    // so we never regress a fulfilled unit back to `organizing`.
                    let pending_units: Vec<SubscriptionWantedItemRow> = units
                        .into_iter()
                        .filter(|u| u.status != "fulfilled")
                        .collect();
                    if pending_units.is_empty() {
                        att.status = "superseded".into();
                        att.failure_reason.clear();
                        self.store.save_subscription_attempt(&att).await?;
                        let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
                        report.completed += 1;
                        continue;
                    }
                    let pending_unit_ids: Vec<i64> = pending_units.iter().map(|u| u.id).collect();
                    let locked_ctx = self.build_locked_media_context(&sub, &media, &pending_units);
                    let snap_id = match poller
                        .prepare_offline_snapshot(
                            &att.target_storage_id,
                            &att.offline_task_id,
                            &st.item_name,
                            &locked_ctx,
                        )
                        .await
                    {
                        Ok(id) => id,
                        Err(e) => {
                            let reason = format!(
                                "云端离线完成后创建资源快照失败，已拉黑并释放单元重试: {e}"
                            );
                            self.fail_and_release_attempt(
                                &mut att,
                                &pending_unit_ids,
                                &reason,
                                true,
                                now,
                            )
                            .await?;
                            report.timed_out_or_failed += 1;
                            report.warnings.push(reason.clone());
                            let _ = self
                                .store
                                .record_subscription_activity(&SubscriptionActivityRow {
                                    subscription_id: att.subscription_id,
                                    event_type: "cloud_offline_pipeline_failed".into(),
                                    dedupe_key: format!(
                                        "offline_pipe_fail:{}:{}",
                                        att.subscription_id, att.id
                                    ),
                                    summary: reason,
                                    ..Default::default()
                                })
                                .await;
                            continue;
                        }
                    };
                    let has_upgrade = self.any_unit_has_upgrade(&pending_unit_ids).await?;
                    let job_id = self
                        .create_locked_pipeline_job(&sub, att.id, &locked_ctx, snap_id, has_upgrade)
                        .await?;

                    att.status = "imported".into();
                    att.pipeline_job_id = Some(job_id);
                    att.failure_reason.clear();
                    self.store.save_subscription_attempt(&att).await?;

                    for mut u in pending_units {
                        u.status = "organizing".into();
                        u.current_storage_id = att.target_storage_id.clone();
                        self.store.upsert_wanted_item(&u).await?;
                        let mut sel = load_wanted_selection_state(&self.store, u.id)
                            .await?
                            .unwrap_or_default();
                        sel.active_attempt_id = Some(att.id);
                        sel.pipeline_job_id = Some(job_id);
                        save_wanted_selection_state(&self.store, u.id, Some(&sel)).await?;
                    }

                    let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
                    report.completed += 1;
                    report.pipeline_jobs_created.push(job_id);

                    let _ = self
                        .store
                        .record_subscription_activity(&SubscriptionActivityRow {
                            subscription_id: att.subscription_id,
                            event_type: "cloud_offline_completed".into(),
                            dedupe_key: format!("offline_ok:{}:{}", att.subscription_id, job_id),
                            summary: format!(
                                "云端离线任务完成（{} 单元），已创建锁定整理流水线 #{}",
                                unit_ids.len(),
                                job_id
                            ),
                            ..Default::default()
                        })
                        .await;
                }
                Ok(st) if st.state == OfflineTaskState::Failed => {
                    let reason = if st.message.trim().is_empty() {
                        "云端离线任务失败，已拉黑该候选等待换源".to_owned()
                    } else {
                        st.message
                    };
                    self.fail_and_release_attempt(&mut att, &unit_ids, &reason, true, now)
                        .await?;
                    report.timed_out_or_failed += 1;
                    let _ = self
                        .store
                        .record_subscription_activity(&SubscriptionActivityRow {
                            subscription_id: att.subscription_id,
                            event_type: "cloud_offline_failed".into(),
                            dedupe_key: format!("offline_fail:{}:{}", att.subscription_id, att.id),
                            summary: reason,
                            ..Default::default()
                        })
                        .await;
                }
                Ok(_) => {
                    let created_at = parse_compat_timestamp(&att.created_at).unwrap_or(now);
                    if now - created_at >= timeout_dur {
                        let reason = format!(
                            "云端离线超过 {} 分钟未完成，已拉黑并释放单元换源重试",
                            timeout_mins
                        );
                        self.fail_and_release_attempt(&mut att, &unit_ids, &reason, true, now)
                            .await?;
                        report.timed_out_or_failed += 1;
                        let _ = self
                            .store
                            .record_subscription_activity(&SubscriptionActivityRow {
                                subscription_id: att.subscription_id,
                                event_type: "cloud_offline_timeout".into(),
                                dedupe_key: format!(
                                    "offline_timeout:{}:{}",
                                    att.subscription_id, att.id
                                ),
                                summary: reason,
                                ..Default::default()
                            })
                            .await;
                    }
                }
                Err(e) => {
                    report
                        .warnings
                        .push(format!("查询离线任务 #{} 失败: {e}", att.id));
                }
            }
        }
        Ok(report)
    }

    // -------------------------------------------------------------------------
    // Poll 2: PT Attempts (Landing Brake, Trial Swap, Seed Guard, Hardlink Stage)
    // -------------------------------------------------------------------------

    /// Run ONLY seed-guard `cleanup_pending` cleanup (safe to run even when the subscription
    /// sweep scheduler is paused so already-uploaded torrents do not linger forever).
    pub async fn poll_pt_cleanup_pending_only(
        &self,
        backend: &dyn PtDeliveryBackend,
    ) -> Result<PtPollReport> {
        let mut report = PtPollReport::default();
        let attempts = self
            .store
            .list_attempts_by_statuses(Some("pt_upload"), &["cleanup_pending"])
            .await?;
        for mut att in attempts {
            report.checked_attempts += 1;
            match self
                .try_cleanup_seed_guarded_attempt(&mut att, backend)
                .await
            {
                Ok(true) => report.seed_cleaned += 1,
                Ok(false) => {}
                Err(e) => {
                    report
                        .warnings
                        .push(format!("保种清理尝试 #{} 失败: {e}", att.id));
                }
            }
        }
        Ok(report)
    }

    pub async fn poll_pt_attempts(
        &self,
        backend: &dyn PtDeliveryBackend,
        now: DateTime<Utc>,
    ) -> Result<PtPollReport> {
        let mut report = PtPollReport::default();
        let attempts = self
            .store
            .list_attempts_by_statuses(
                Some("pt_upload"),
                &[
                    "submitting",
                    "active",
                    "trial",
                    "replacement_pending",
                    "cleanup_pending",
                ],
            )
            .await?;

        let stalled_mins = self.config.stalled_minutes_before_replace.max(1) as i64;
        let fallback_mins = self
            .config
            .stalled_minutes_before_fallback
            .max(stalled_mins as u64) as i64;
        let trial_min_bytes = if self.config.trial_min_bytes_growth > 0 {
            self.config.trial_min_bytes_growth as i64
        } else {
            DEFAULT_TRIAL_MIN_BYTES_GROWTH
        };

        let mut cancelled_trial_ids: HashSet<i64> = HashSet::new();

        for mut att in attempts {
            if cancelled_trial_ids.contains(&att.id) {
                continue;
            }
            report.checked_attempts += 1;

            // A. Seed guard cleanup for completed & uploaded torrents.
            if att.status == "cleanup_pending" {
                match self
                    .try_cleanup_seed_guarded_attempt(&mut att, backend)
                    .await
                {
                    Ok(true) => report.seed_cleaned += 1,
                    Ok(false) => {}
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("保种清理尝试 #{} 失败: {e}", att.id));
                    }
                }
                continue;
            }

            let Some(sub) = self.store.get_subscription(att.subscription_id).await? else {
                continue;
            };
            if sub.status == "paused" {
                continue;
            }
            let unit_ids: Vec<i64> = serde_json::from_str(&att.units_json).unwrap_or_default();

            // B. Cloud-first arrival landing brake: if a faster cloud source already fulfilled
            //    ALL wanted units of this PT attempt, brake immediately instead of wasting ratio/upload!
            if !unit_ids.is_empty() && self.all_units_fulfilled(&unit_ids).await? {
                let (can_del, retain_reason) = self.can_safely_delete_torrent(&att, None).await?;
                if can_del && !att.info_hash.is_empty() && !att.downloader_id.is_empty() {
                    match backend
                        .delete_tasks(
                            &att.downloader_id,
                            std::slice::from_ref(&att.info_hash),
                            true,
                        )
                        .await
                    {
                        Ok(()) => {
                            att.status = "superseded".into();
                            att.failure_reason =
                                "云源已先到达满足全部单元，触发落地刹车取消 PT 任务".into();
                        }
                        Err(e) => {
                            tracing::warn!(
                                attempt_id = att.id,
                                downloader_id = %att.downloader_id,
                                info_hash = %att.info_hash,
                                error = %e,
                                "cloud landing brake failed to delete PT torrent; retaining attempt"
                            );
                            att.status = "retained".into();
                            att.failure_reason = format!(
                                "云源已先到达触发落地刹车，但删除 PT 任务失败（已保留待手动处理）: {e}"
                            );
                            report.warnings.push(format!(
                                "云源落地刹车删除 PT 任务({})失败: {e}",
                                att.info_hash
                            ));
                        }
                    }
                } else {
                    att.status = "retained".into();
                    att.failure_reason = format!("云源已先到达触发落地刹车（{retain_reason}）");
                }
                self.store.save_subscription_attempt(&att).await?;
                let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
                let _ = self
                    .store
                    .record_subscription_activity(&SubscriptionActivityRow {
                        subscription_id: att.subscription_id,
                        event_type: "pt_cloud_landing_brake".into(),
                        dedupe_key: format!("cloud_brake:{}:{}", att.subscription_id, att.id),
                        summary: att.failure_reason.clone(),
                        ..Default::default()
                    })
                    .await;
                report.cloud_landing_braked += 1;
                continue;
            }

            // C. Submitting timeout (> 10m).
            if att.status == "submitting" {
                let created = parse_compat_timestamp(&att.created_at).unwrap_or(now);
                if now - created > ChronoDuration::minutes(DEFAULT_STUCK_DELIVERY_MINS) {
                    let (can_del, retain_reason) =
                        self.can_safely_delete_torrent(&att, None).await?;
                    let fail_msg = if can_del
                        && !att.info_hash.is_empty()
                        && !att.downloader_id.is_empty()
                    {
                        match backend
                            .delete_tasks(
                                &att.downloader_id,
                                std::slice::from_ref(&att.info_hash),
                                true,
                            )
                            .await
                        {
                            Ok(()) => "PT 提交下载任务超时，已取消等待重试".to_owned(),
                            Err(e) => {
                                tracing::warn!(
                                    attempt_id = att.id,
                                    downloader_id = %att.downloader_id,
                                    info_hash = %att.info_hash,
                                    error = %e,
                                    "submitting timeout failed to delete PT torrent"
                                );
                                report.warnings.push(format!(
                                    "PT 提交超时清理种子({})失败: {e}",
                                    att.info_hash
                                ));
                                format!(
                                    "PT 提交下载任务超时，尝试清理种子失败（{e}），已释放等待重试"
                                )
                            }
                        }
                    } else if !att.info_hash.is_empty() && !att.downloader_id.is_empty() {
                        format!("PT 提交下载任务超时，已释放等待重试（{retain_reason}）")
                    } else {
                        "PT 提交下载任务超时，已取消等待重试".to_owned()
                    };
                    self.fail_and_release_attempt(&mut att, &unit_ids, &fail_msg, false, now)
                        .await?;
                    continue;
                }
            }

            if att.info_hash.is_empty() || att.downloader_id.is_empty() {
                continue;
            }
            if att.status == "active"
                && let Some(ref retry_at) = att.next_upload_retry
                && parse_compat_timestamp(retry_at).is_some_and(|t| now < t)
            {
                continue;
            }

            let task = match backend
                .get_torrent(&att.downloader_id, &att.info_hash, false)
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("查询下载任务({})失败: {e}", att.info_hash));
                    continue;
                }
            };

            let Some(task) = task else {
                if att.status == "trial" {
                    let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
                        continue;
                    };
                    if latest.status != "trial" {
                        continue;
                    }
                    att = latest;
                    self.fail_trial_and_restore_original(&mut att, "试用源任务在下载器中消失")
                        .await?;
                    report.trial_failed += 1;
                } else {
                    let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
                        continue;
                    };
                    if is_attempt_terminal_or_uploading(&latest.status) {
                        continue;
                    }
                    att = latest;
                    if att.status == "replacement_pending" {
                        let siblings = self
                            .store
                            .list_subscription_attempts(att.subscription_id, 50)
                            .await?;
                        let has_live_trial = siblings.iter().any(|s| {
                            s.id != att.id
                                && s.replaced_attempt_id == Some(att.id)
                                && s.status == "trial"
                        });
                        if has_live_trial {
                            tracing::warn!(
                                subscription_id = att.subscription_id,
                                attempt_id = att.id,
                                info_hash = %att.info_hash,
                                "replacement_pending torrent disappeared while live sibling trial is active; preserving replacement_pending for trial promotion"
                            );
                            continue;
                        }
                    }
                    self.fail_and_release_attempt(
                        &mut att,
                        &unit_ids,
                        "下载任务已在下载器中被移除",
                        false,
                        now,
                    )
                    .await?;
                }
                continue;
            };

            if !task.save_path.is_empty() && att.save_path.is_empty() {
                att.save_path = task.save_path.clone();
            }
            // Promote `submitting` -> `active` immediately once the downloader confirms the torrent
            // exists, preventing the 10-minute submitting-timeout cleanup from deleting a live download.
            if att.status == "submitting" {
                att.status = "active".into();
                if let Err(e) = self.store.save_subscription_attempt(&att).await {
                    report
                        .warnings
                        .push(format!("推进提交中尝试 #{} 至 active 失败: {e}", att.id));
                }
            }

            // D. Trial attempt promotion or failure.
            if att.status == "trial" {
                let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
                    continue;
                };
                if latest.status != "trial" {
                    continue;
                }
                att = latest;
                if !task.save_path.is_empty() && att.save_path.is_empty() {
                    att.save_path = task.save_path.clone();
                }

                if task.downloaded_bytes >= trial_min_bytes || task.is_completed() {
                    if self.promote_trial_attempt(&mut att, &task, backend).await? {
                        report.trial_promoted += 1;
                        if task.is_completed()
                            && let Some(job_id) = self
                                .handle_completed_pt_attempt(
                                    &mut att,
                                    &sub,
                                    &task,
                                    backend,
                                    now,
                                    &mut report,
                                )
                                .await?
                        {
                            report.pipeline_jobs_created.push(job_id);
                        }
                    }
                    continue;
                }
                let stalled = self.update_stall_tracker(&mut att, &task, now).await?;
                if stalled >= ChronoDuration::minutes(stalled_mins) {
                    let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
                        continue;
                    };
                    if latest.status != "trial" {
                        continue;
                    }
                    att = latest;
                    let orig_att = match att.replaced_attempt_id {
                        Some(old_id) => self.store.get_subscription_attempt(old_id).await?,
                        None => None,
                    };
                    self.fail_trial_and_restore_original(
                        &mut att,
                        &format!("试用源 {stalled_mins} 分钟无有效下载增长"),
                    )
                    .await?;
                    let same_as_orig = orig_att.as_ref().is_some_and(|orig| {
                        !orig.info_hash.is_empty()
                            && !att.info_hash.is_empty()
                            && att.info_hash.eq_ignore_ascii_case(&orig.info_hash)
                    });
                    let (can_del, _retain_reason) = self
                        .can_safely_delete_torrent(&att, orig_att.as_ref())
                        .await?;
                    if !same_as_orig
                        && can_del
                        && !att.info_hash.is_empty()
                        && !att.downloader_id.is_empty()
                        && let Err(e) = backend
                            .delete_tasks(
                                &att.downloader_id,
                                std::slice::from_ref(&att.info_hash),
                                true,
                            )
                            .await
                    {
                        tracing::warn!(
                            attempt_id = att.id,
                            downloader_id = %att.downloader_id,
                            info_hash = %att.info_hash,
                            error = %e,
                            "failed to delete stalled trial torrent"
                        );
                        report
                            .warnings
                            .push(format!("清理停滞试用种({})失败: {e}", att.info_hash));
                    }
                    report.trial_failed += 1;
                }
                continue;
            }

            // E. Completed PT torrent -> hardlink staging & upload handoff -> locked MediaPipelineJob.
            if task.is_completed()
                && matches!(
                    att.status.as_str(),
                    "active" | "submitting" | "replacement_pending"
                )
            {
                let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
                    continue;
                };
                if is_attempt_terminal_or_uploading(&latest.status)
                    || !matches!(
                        latest.status.as_str(),
                        "active" | "submitting" | "replacement_pending"
                    )
                {
                    continue;
                }
                att = latest;
                if !task.save_path.is_empty() && att.save_path.is_empty() {
                    att.save_path = task.save_path.clone();
                }
                if att.status == "replacement_pending" {
                    let cancelled = self.cancel_sibling_trials(&att, backend).await?;
                    cancelled_trial_ids.extend(cancelled);
                    att.status = "active".into();
                    self.store.save_subscription_attempt(&att).await?;
                }
                match self
                    .handle_completed_pt_attempt(&mut att, &sub, &task, backend, now, &mut report)
                    .await
                {
                    Ok(Some(job_id)) => report.pipeline_jobs_created.push(job_id),
                    Ok(None) => {}
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("处理已完成 PT 尝试 #{} 失败: {e}", att.id));
                    }
                }
                continue;
            }

            // F. Active stall tracking -> directory landing brake -> parallel trial swap -> fallback.
            if att.status == "active" {
                let stalled = match self.update_stall_tracker(&mut att, &task, now).await {
                    Ok(d) => d,
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("更新 PT 停滞计数 #{} 失败: {e}", att.id));
                        continue;
                    }
                };
                if stalled >= ChronoDuration::minutes(stalled_mins) {
                    let save_path = if !task.save_path.is_empty() {
                        task.save_path.as_str()
                    } else {
                        att.save_path.as_str()
                    };
                    if !save_path.is_empty() {
                        match backend
                            .check_local_landing_dir(&att.downloader_id, save_path)
                            .await
                        {
                            Ok(landing) if !landing.readable => {
                                let _ = self.record_landing_brake_notice(&att, &landing).await;
                                report.dir_landing_braked += 1;
                                continue;
                            }
                            Ok(landing) => {
                                let _ = self.resolve_landing_brake_notice(&att, &landing).await;
                            }
                            Err(e) => {
                                report
                                    .warnings
                                    .push(format!("检查落地目录({})失败: {e}", save_path));
                            }
                        }
                    }

                    match self
                        .start_parallel_trial_replacement(&mut att, &sub, backend, now)
                        .await
                    {
                        Ok(true) => {
                            report.trial_started += 1;
                            continue;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            report
                                .warnings
                                .push(format!("并行试用换源尝试 #{} 失败: {e}", att.id));
                        }
                    }

                    let eff_fallback = if task.downloaded_bytes > 0
                        || att.last_downloaded_bytes > 0
                        || task.progress >= 0.01
                    {
                        ChronoDuration::minutes(fallback_mins * 3)
                    } else {
                        ChronoDuration::minutes(fallback_mins)
                    };
                    if stalled >= eff_fallback {
                        if let Err(e) = self
                            .fallback_stalled_pt_attempt(&mut att, &unit_ids, stalled, backend, now)
                            .await
                        {
                            report
                                .warnings
                                .push(format!("停滞回退尝试 #{} 失败: {e}", att.id));
                        } else {
                            report.stalled_fallback += 1;
                        }
                    }
                }
            }
        }

        Ok(report)
    }

    async fn update_stall_tracker(
        &self,
        att: &mut SubscriptionAttemptRow,
        task: &PtTorrentStatus,
        now: DateTime<Utc>,
    ) -> Result<ChronoDuration> {
        if task.downloaded_bytes > att.last_downloaded_bytes {
            att.last_downloaded_bytes = task.downloaded_bytes;
            att.stalled_since = None;
            self.store.save_subscription_attempt(att).await?;
            return Ok(ChronoDuration::zero());
        }
        if task.download_speed > 0 {
            att.stalled_since = None;
            self.store.save_subscription_attempt(att).await?;
            return Ok(ChronoDuration::zero());
        }
        match att
            .stalled_since
            .as_deref()
            .and_then(parse_compat_timestamp)
        {
            Some(since) => Ok(now - since),
            None => {
                att.stalled_since = Some(now.to_rfc3339());
                self.store.save_subscription_attempt(att).await?;
                Ok(ChronoDuration::zero())
            }
        }
    }

    async fn resolve_landing_brake_notice(
        &self,
        att: &SubscriptionAttemptRow,
        landing: &LandingCheckResult,
    ) -> Result<()> {
        if landing.local_dir.trim().is_empty() {
            return Ok(());
        }
        let key = format!("landing_brake:{}:{}", att.downloader_id, landing.local_dir);
        let _ = self.store.resolve_subscription_notice(&key).await?;
        Ok(())
    }

    async fn record_landing_brake_notice(
        &self,
        att: &SubscriptionAttemptRow,
        landing: &LandingCheckResult,
    ) -> Result<()> {
        let reason = if landing.reason.trim().is_empty() {
            format!(
                "下载器 {} 落点目录不可见（{}），触发目录级落地刹车",
                att.downloader_id, landing.local_dir
            )
        } else {
            landing.reason.clone()
        };
        let _ = self
            .store
            .upsert_subscription_notice(&SubscriptionNoticeRow {
                dedupe_key: format!("landing_brake:{}:{}", att.downloader_id, landing.local_dir),
                scope: "landing_brake".into(),
                severity: "error".into(),
                status: "active".into(),
                target_id: att.downloader_id.clone(),
                payload_json: serde_json::json!({
                    "downloader_id": att.downloader_id,
                    "local_dir": landing.local_dir,
                    "reason": reason,
                })
                .to_string(),
                ..Default::default()
            })
            .await;
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: att.subscription_id,
                event_type: "landing_brake_triggered".into(),
                dedupe_key: format!(
                    "landing_brake:{}:{}",
                    att.subscription_id, landing.local_dir
                ),
                summary: reason,
                ..Default::default()
            })
            .await;
        Ok(())
    }

    async fn start_parallel_trial_replacement(
        &self,
        old_att: &mut SubscriptionAttemptRow,
        sub: &SubscriptionRow,
        backend: &dyn PtDeliveryBackend,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(false);
        };
        let seasons = self.store.list_media_seasons(media.id).await?;
        let unit_ids: Vec<i64> = serde_json::from_str(&old_att.units_json).unwrap_or_default();
        let units = self.load_wanted_by_ids(&unit_ids).await?;
        if units.is_empty() {
            return Ok(false);
        }

        let (blacklisted_fps, blacklisted_keys) = self
            .store
            .list_blacklisted_keys_for_subscription(sub.id)
            .await?;
        let candidates = self
            .store
            .list_candidates_for_media(
                &hexgate_db::MediaCandidateFilter {
                    tmdb_id: media.tmdb_id,
                    imdb_id: media.imdb_id.clone(),
                    douban_id: media.douban_id.clone(),
                    titles: vec![media.title.clone(), media.original_title.clone()],
                    now_iso: Some(now.to_rfc3339()),
                },
                200,
            )
            .await?;
        let candidates =
            crate::shares::filter_candidates_for_subscription(&sub.source_ids_json, &candidates);

        let media_meta: MediaIdentityMeta = self
            .store
            .get_user_preference(WANTED_STATE_USER_KEY, &format!("media:{}:meta", media.id))
            .await?
            .and_then(|row| serde_json::from_str(&row.value_json).ok())
            .unwrap_or_default();
        let mut ident = MediaIdentity::from_media_row(&media, &seasons);
        if !media_meta.original_language.trim().is_empty() {
            ident.original_language = media_meta.original_language;
        }
        if !media_meta.origin_countries.is_empty() {
            ident.origin_countries = media_meta.origin_countries;
        }
        if !media_meta.genre_ids.is_empty() {
            ident.genre_ids = media_meta.genre_ids;
        }
        if !media_meta.aliases.is_empty() {
            ident.aliases.extend(media_meta.aliases);
        }
        if !media_meta.identity_twins.is_empty() {
            ident.identity_twins = media_meta.identity_twins;
        }
        let prepared = prepare_media_identity(ident);

        let is_rule_mode = sub.selection_mode.trim().eq_ignore_ascii_case("rule");
        let bound_rule_set = if is_rule_mode {
            let Some(rs_id) = sub.rule_set_id.filter(|&id| id > 0) else {
                return Ok(false);
            };
            match load_rule_set_by_id(&self.store, rs_id).await? {
                Some(rs) => Some(rs),
                None => return Ok(false),
            }
        } else {
            None
        };

        // D3-P1-3: Load upgrade baselines for target units so a stalled wash/upgrade PT download
        // NEVER gets replaced by a lower- or same-quality candidate.
        let mut upgrade_baselines: Vec<QualitySnapshot> = Vec::new();
        for u in &units {
            if let Some(sel) = load_wanted_selection_state(&self.store, u.id).await?
                && sel.upgrade_pending
                && let Some(from_q) = sel.upgrade_from_quality
            {
                upgrade_baselines.push(from_q);
            }
        }

        let mut smart_policy = if let Some(sub_pol) = self
            .store
            .get_user_preference("sub_smart_memory", &sub.id.to_string())
            .await
            .ok()
            .flatten()
            .and_then(|r| serde_json::from_str::<crate::smart::SmartPolicy>(&r.value_json).ok())
        {
            sub_pol
        } else {
            let mem = load_smart_memory(&self.store).await.unwrap_or_default();
            let mut pol = mem.defaults;
            if !mem.watchable_languages.is_empty() {
                pol.watchable_languages = mem.watchable_languages;
            }
            pol
        };
        if sub.upgrade_enabled || !upgrade_baselines.is_empty() {
            smart_policy.allow_upgrade = true;
        }

        let mut ranked_cands: Vec<(f64, ResourceCandidateRow, QualitySnapshot)> = Vec::new();

        for cand in candidates {
            let link_kind = classify_resource_link(&cand.download_url, &cand.source_kind);
            if !matches!(
                link_kind,
                ResourceLinkKind::Torrent | ResourceLinkKind::Magnet
            ) {
                continue;
            }
            if cand.fingerprint == old_att.candidate_fingerprint
                || (!old_att.info_hash.is_empty()
                    && cand.info_hash.eq_ignore_ascii_case(&old_att.info_hash))
                || is_candidate_blacklisted(
                    &cand.fingerprint,
                    &cand.info_hash,
                    &cand.download_url,
                    &blacklisted_fps,
                    &blacklisted_keys,
                )
            {
                continue;
            }
            if cand.hit_and_run == Some(true) && self.config.seed_guard.respect_hr {
                continue;
            }
            let cand_in = CandidateIdentityInput::from(&cand);
            let parsed = parse_candidate(&cand_in);
            let id_match = match_prepared_identity(&prepared, &cand_in, &parsed);
            if !id_match.matched || id_match.id_conflict {
                continue;
            }
            let matched = match_candidate_to_pending_units(
                now,
                &media.kind,
                media.year as i32,
                &cand_in,
                &parsed,
                &id_match,
                &seasons,
                &units,
            );
            if matched.len() < units.len() {
                continue;
            }

            let score = if let Some(ref rs) = bound_rule_set {
                let verdict = evaluate_rule_set_for_media(&media.kind, &cand_in, &parsed, &rs.spec);
                if !verdict.accepted {
                    continue;
                }
                verdict.score
            } else {
                if smart_eligible(&cand_in, &parsed, &smart_policy).is_err() {
                    continue;
                }
                if !watchable(&prepared.media, &parsed, &smart_policy.watchable_languages) {
                    continue;
                }
                let (res_rank, src_rank) =
                    quality_vector(&parsed.resolution, &parsed.source_tier).unwrap_or((0, 0));
                f64::from(res_rank * 100 + src_rank * 10)
            };

            let incoming_quality = snapshot_from_parsed(&parsed);
            if !upgrade_baselines.is_empty() {
                let satisfies_upgrade = if let Some(ref rs) = bound_rule_set {
                    upgrade_baselines.iter().all(|from_q| {
                        is_rule_upgrade(&incoming_quality, from_q, &rs.spec, &rs.upgrade_ladder)
                    })
                } else {
                    upgrade_baselines.iter().all(|from_q| {
                        is_smart_upgrade(&prepared.media, &incoming_quality, from_q, &smart_policy)
                    })
                };
                if !satisfies_upgrade {
                    continue;
                }
            }

            ranked_cands.push((score, cand, incoming_quality));
        }

        if ranked_cands.is_empty() {
            return Ok(false);
        }
        ranked_cands.sort_by(|a, b| b.0.total_cmp(&a.0));

        for (_, alt, alt_quality) in ranked_cands {
            let mut candidate_files = backend
                .inspect_trial_torrent_files(&old_att.downloader_id, &alt)
                .await
                .unwrap_or_default();
            if candidate_files.is_empty() {
                candidate_files = extract_torrent_files_from_parsed_json(&alt.parsed_json);
            }
            let has_video_files = candidate_files.iter().any(|f| is_video_file(&f.name));
            let pre_plan = if !candidate_files.is_empty() {
                select_pt_torrent_files_for_wanted(&media, &seasons, &units, &candidate_files).ok()
            } else {
                None
            };
            let mut selected_files: Vec<i64> = pre_plan
                .as_ref()
                .map_or_else(Vec::new, |plan| plan.selected_file_indexes.clone());
            let pre_covers_all = pre_plan.as_ref().is_some_and(|plan| {
                units
                    .iter()
                    .all(|u| plan.matched_wanted_ids.contains(&u.id))
            });

            // D3-P2-1: Intercept `.torrent` containing video files when selective episode matching
            // yields an empty selection or fails to cover all target wanted units (e.g. partial
            // season pack) instead of falling back to a full-pack or incomplete replacement.
            if !candidate_files.is_empty()
                && has_video_files
                && (selected_files.is_empty() || !pre_covers_all)
            {
                let matched_count = pre_plan
                    .as_ref()
                    .map_or(0, |plan| plan.matched_wanted_ids.len());
                let _ = self
                    .store
                    .record_subscription_activity(&SubscriptionActivityRow {
                        subscription_id: sub.id,
                        event_type: "pt_file_mismatch".into(),
                        summary: format!(
                            "并行试用候选含视频文件（共 {} 个文件）但仅覆盖 {}/{} 个目标单元，已拦截跳过：{}",
                            candidate_files.len(),
                            matched_count,
                            units.len(),
                            alt.title
                        ),
                        ..Default::default()
                    })
                    .await;
                continue;
            }

            let submit_res = match backend
                .add_trial_torrent(
                    &old_att.downloader_id,
                    &alt,
                    &selected_files,
                    candidate_files.len(),
                )
                .await
            {
                Ok(res) if !res.info_hash.trim().is_empty() => res,
                Ok(_) => {
                    tracing::warn!(
                        subscription_id = sub.id,
                        candidate_title = %alt.title,
                        "parallel trial replacement returned empty info_hash; trying next candidate"
                    );
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        subscription_id = sub.id,
                        candidate_title = %alt.title,
                        error = %err,
                        "parallel trial replacement submit failed; trying next candidate"
                    );
                    continue;
                }
            };
            let new_hash = submit_res.info_hash.trim().to_ascii_lowercase();
            // D3-P2-2: Guard against submitting a trial whose resolved info_hash matches the
            // stalled original torrent; continue trying subsequent ranked candidates instead of
            // aborting replacement.
            if !new_hash.is_empty() && new_hash.eq_ignore_ascii_case(&old_att.info_hash) {
                tracing::warn!(
                    subscription_id = sub.id,
                    info_hash = %new_hash,
                    candidate_title = %alt.title,
                    "parallel trial replacement resolved to stalled original info_hash; skipping to next candidate"
                );
                continue;
            }

            if selected_files.is_empty()
                && let Ok(Some(task)) = backend
                    .get_torrent(&old_att.downloader_id, &new_hash, true)
                    .await
                && !task.files.is_empty()
            {
                let live_has_video = task.files.iter().any(|f| is_video_file(&f.name));
                let live_plan =
                    select_pt_torrent_files_for_wanted(&media, &seasons, &units, &task.files).ok();
                let live_selected = live_plan
                    .as_ref()
                    .map_or_else(Vec::new, |plan| plan.selected_file_indexes.clone());
                let live_covers_all = live_plan.as_ref().is_some_and(|plan| {
                    units
                        .iter()
                        .all(|u| plan.matched_wanted_ids.contains(&u.id))
                });
                if live_has_video && (live_selected.is_empty() || !live_covers_all) {
                    let matched_count = live_plan
                        .as_ref()
                        .map_or(0, |plan| plan.matched_wanted_ids.len());
                    let _ = self
                        .store
                        .record_subscription_activity(&SubscriptionActivityRow {
                            subscription_id: sub.id,
                            event_type: "pt_file_mismatch".into(),
                            summary: format!(
                                "并行试用候选实时元数据含视频文件（共 {} 个）但仅覆盖 {}/{} 个目标单元，已清理并跳过：{}",
                                task.files.len(),
                                matched_count,
                                units.len(),
                                alt.title
                            ),
                            ..Default::default()
                        })
                        .await;
                    if !submit_res.already_exists
                        && let Err(e) = backend
                            .delete_tasks(
                                &old_att.downloader_id,
                                std::slice::from_ref(&new_hash),
                                true,
                            )
                            .await
                    {
                        tracing::warn!(
                            subscription_id = sub.id,
                            downloader_id = %old_att.downloader_id,
                            info_hash = %new_hash,
                            error = %e,
                            "failed to clean up mismatched parallel trial torrent"
                        );
                    }
                    continue;
                }
                if !live_selected.is_empty() {
                    if submit_res.already_exists {
                        let currently_selected: HashSet<i64> = task
                            .files
                            .iter()
                            .filter(|f| f.selected)
                            .map(|f| f.index)
                            .collect();
                        let all_selected = live_selected
                            .iter()
                            .all(|idx| currently_selected.contains(idx));
                        if !all_selected {
                            let mut union_selected: Vec<i64> = currently_selected
                                .into_iter()
                                .chain(live_selected.iter().copied())
                                .collect();
                            union_selected.sort_unstable();
                            union_selected.dedup();
                            if let Err(err) = backend
                                .apply_trial_file_selection(
                                    &old_att.downloader_id,
                                    &new_hash,
                                    &union_selected,
                                )
                                .await
                            {
                                tracing::warn!(
                                    subscription_id = sub.id,
                                    info_hash = %new_hash,
                                    candidate_title = %alt.title,
                                    error = %err,
                                    "parallel trial post-submit additive file selection failed on existing torrent; trying next candidate"
                                );
                                continue;
                            }
                        }
                    } else if let Err(err) = backend
                        .apply_trial_file_selection(
                            &old_att.downloader_id,
                            &new_hash,
                            &live_selected,
                        )
                        .await
                    {
                        tracing::warn!(
                            subscription_id = sub.id,
                            info_hash = %new_hash,
                            candidate_title = %alt.title,
                            error = %err,
                            "parallel trial post-submit file selection failed; cleaning up owned torrent and trying next candidate"
                        );
                        if let Err(e) = backend
                            .delete_tasks(
                                &old_att.downloader_id,
                                std::slice::from_ref(&new_hash),
                                true,
                            )
                            .await
                        {
                            tracing::warn!(
                                subscription_id = sub.id,
                                downloader_id = %old_att.downloader_id,
                                info_hash = %new_hash,
                                error = %e,
                                "failed to clean up parallel trial torrent after file selection error"
                            );
                        }
                        continue;
                    }
                    selected_files = live_selected;
                }
            }
            let selected_files_json =
                serde_json::to_string(&selected_files).unwrap_or_else(|_| "[]".into());
            let quality_json = alt_quality
                .marshal_full_json()
                .unwrap_or_else(|_| "{}".into());

            old_att.status = "replacement_pending".into();
            self.store.save_subscription_attempt(old_att).await?;

            let _trial_id = self
                .store
                .create_subscription_attempt(&SubscriptionAttemptRow {
                    subscription_id: sub.id,
                    candidate_id: (alt.id > 0).then_some(alt.id),
                    candidate_fingerprint: alt.fingerprint.clone(),
                    units_json: old_att.units_json.clone(),
                    delivery_method: "pt_upload".into(),
                    owned_by_hexgate: !submit_res.already_exists,
                    target_storage_id: old_att.target_storage_id.clone(),
                    downloader_id: old_att.downloader_id.clone(),
                    info_hash: new_hash,
                    selected_files_json,
                    status: "trial".into(),
                    replaced_attempt_id: Some(old_att.id),
                    quality_json,
                    ..Default::default()
                })
                .await?;

            let _ = self
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: sub.id,
                    event_type: "pt_trial_started".into(),
                    summary: format!("PT 任务停滞，已并行启动试用换源：{}", alt.title),
                    ..Default::default()
                })
                .await;
            return Ok(true);
        }

        Ok(false)
    }

    async fn cancel_trial_without_blacklist(
        &self,
        trial_att: &mut SubscriptionAttemptRow,
        old_info_hash: Option<&str>,
        backend: &dyn PtDeliveryBackend,
        reason: &str,
    ) -> Result<()> {
        let same_as_old = old_info_hash.is_some_and(|h| {
            !h.is_empty()
                && !trial_att.info_hash.is_empty()
                && h.eq_ignore_ascii_case(&trial_att.info_hash)
        });
        let (can_del, _retain_reason) = self.can_safely_delete_torrent(trial_att, None).await?;
        if !same_as_old
            && can_del
            && !trial_att.info_hash.is_empty()
            && !trial_att.downloader_id.is_empty()
            && let Err(e) = backend
                .delete_tasks(
                    &trial_att.downloader_id,
                    std::slice::from_ref(&trial_att.info_hash),
                    true,
                )
                .await
        {
            tracing::warn!(
                attempt_id = trial_att.id,
                downloader_id = %trial_att.downloader_id,
                info_hash = %trial_att.info_hash,
                error = %e,
                "failed to delete cancelled trial torrent"
            );
        }
        trial_att.status = "cancelled".into();
        trial_att.blacklisted = false;
        trial_att.failure_reason = reason.to_owned();
        self.store.save_subscription_attempt(trial_att).await?;
        Ok(())
    }

    async fn resolve_attempt_quality_snapshot(
        &self,
        att: &SubscriptionAttemptRow,
        fallback_title: &str,
    ) -> Option<QualitySnapshot> {
        let has_quality_fields = |snap: &QualitySnapshot| {
            !snap.resolution.is_empty()
                || !snap.source_tier.is_empty()
                || !snap.hdr.is_empty()
                || !snap.video_codec.is_empty()
        };

        let trimmed = att.quality_json.trim();
        if !trimmed.is_empty()
            && trimmed != "{}"
            && trimmed != "null"
            && let Ok(snap) = serde_json::from_str::<QualitySnapshot>(trimmed)
            && has_quality_fields(&snap)
        {
            return Some(snap);
        }
        if let Some(cid) = att.candidate_id.filter(|&id| id > 0)
            && let Ok(Some(cand)) = self.store.get_resource_candidate(cid).await
        {
            let cand_in = CandidateIdentityInput::from(&cand);
            let parsed = parse_candidate(&cand_in);
            let snap = snapshot_from_parsed(&parsed);
            if has_quality_fields(&snap) {
                return Some(snap);
            }
        }
        if !fallback_title.trim().is_empty() {
            let parsed = parse_candidate(&CandidateIdentityInput {
                title: fallback_title.trim().to_owned(),
                ..Default::default()
            });
            let snap = snapshot_from_parsed(&parsed);
            if has_quality_fields(&snap) {
                return Some(snap);
            }
        }
        None
    }

    async fn promote_trial_attempt(
        &self,
        trial_att: &mut SubscriptionAttemptRow,
        task: &PtTorrentStatus,
        backend: &dyn PtDeliveryBackend,
    ) -> Result<bool> {
        // Reload trial_att from DB and verify it is still in "trial" state so stale snapshots
        // never resurrect an already-cancelled trial.
        let Some(latest_trial) = self.store.get_subscription_attempt(trial_att.id).await? else {
            return Ok(false);
        };
        if latest_trial.status != "trial" {
            *trial_att = latest_trial;
            return Ok(false);
        }
        *trial_att = latest_trial;
        if !task.save_path.is_empty() && trial_att.save_path.is_empty() {
            trial_att.save_path = task.save_path.clone();
        }

        // Reload old_att and verify it is still "replacement_pending".
        // If old_att already progressed (uploading/imported/cleanup_pending/completed) or left
        // replacement_pending, abort promotion and cancel this trial without blacklisting.
        let old_att_opt = match trial_att.replaced_attempt_id {
            Some(old_id) => {
                let Some(old_att) = self.store.get_subscription_attempt(old_id).await? else {
                    self.cancel_trial_without_blacklist(
                        trial_att,
                        None,
                        backend,
                        "原种记录不存在，中止试用源晋升并取消",
                    )
                    .await?;
                    return Ok(false);
                };
                if old_att.status != "replacement_pending" {
                    let reason = if matches!(
                        old_att.status.as_str(),
                        "uploading" | "imported" | "cleanup_pending" | "completed"
                    ) {
                        format!("原种已推进至 {} 阶段，中止试用源晋升并取消", old_att.status)
                    } else {
                        format!(
                            "原种当前状态为 {}（非 replacement_pending），中止试用源晋升并取消",
                            old_att.status
                        )
                    };
                    let old_hash = old_att.info_hash.clone();
                    self.cancel_trial_without_blacklist(
                        trial_att,
                        Some(&old_hash),
                        backend,
                        &reason,
                    )
                    .await?;
                    return Ok(false);
                }
                Some(old_att)
            }
            None => None,
        };

        // Verify associated wanted units have not already entered organizing / fulfilled.
        let unit_ids: Vec<i64> = serde_json::from_str(&trial_att.units_json).unwrap_or_default();
        let wanted_units = self.load_wanted_by_ids(&unit_ids).await?;
        if wanted_units
            .iter()
            .any(|u| matches!(u.status.as_str(), "organizing" | "fulfilled"))
        {
            let old_hash = old_att_opt.as_ref().map(|a| a.info_hash.as_str());
            self.cancel_trial_without_blacklist(
                trial_att,
                old_hash,
                backend,
                "关联单元已进入整理或满足阶段，中止试用源晋升并取消",
            )
            .await?;
            return Ok(false);
        }

        let promoted_quality = self
            .resolve_attempt_quality_snapshot(trial_att, &task.root_name)
            .await;

        trial_att.status = "active".into();
        trial_att.last_downloaded_bytes = task.downloaded_bytes;
        trial_att.stalled_since = None;
        if let Some(ref snap) = promoted_quality
            && matches!(trial_att.quality_json.trim(), "" | "{}" | "null")
            && let Ok(json) = snap.marshal_full_json()
        {
            trial_att.quality_json = json;
        }
        self.store.save_subscription_attempt(trial_att).await?;

        for mut u in wanted_units {
            u.active_info_hash = trial_att.info_hash.clone();
            self.store.upsert_wanted_item(&u).await?;
            let mut sel = load_wanted_selection_state(&self.store, u.id)
                .await?
                .unwrap_or_default();
            sel.active_attempt_id = Some(trial_att.id);
            if sel.upgrade_pending
                && let Some(ref snap) = promoted_quality
            {
                sel.upgrade_target_quality = Some(snap.clone());
            }
            save_wanted_selection_state(&self.store, u.id, Some(&sel)).await?;
        }

        if let Some(mut old_att) = old_att_opt {
            old_att.blacklisted = true;
            let (can_del, retain_reason) = self
                .can_safely_delete_torrent(&old_att, Some(trial_att))
                .await?;
            if can_del && !old_att.info_hash.is_empty() && !old_att.downloader_id.is_empty() {
                match backend
                    .delete_tasks(
                        &old_att.downloader_id,
                        std::slice::from_ref(&old_att.info_hash),
                        true,
                    )
                    .await
                {
                    Ok(()) => {
                        old_att.status = "superseded".into();
                        old_att.failure_reason = "已由试用源晋升替换并安全清理旧种".into();
                    }
                    Err(e) => {
                        tracing::warn!(
                            attempt_id = old_att.id,
                            downloader_id = %old_att.downloader_id,
                            info_hash = %old_att.info_hash,
                            error = %e,
                            "trial promotion failed to delete superseded torrent; marking retained"
                        );
                        old_att.status = "retained".into();
                        old_att.failure_reason =
                            format!("已由试用源晋升替换，但清理旧种失败（已保留）: {e}");
                    }
                }
            } else {
                old_att.status = "retained".into();
                old_att.failure_reason = retain_reason;
            }
            self.store.save_subscription_attempt(&old_att).await?;
            let rebound = self
                .store
                .rebind_episode_claims_attempt(old_att.id, trial_att.id, &trial_att.info_hash)
                .await?;
            if rebound == 0 && !unit_ids.is_empty() {
                let _ = self
                    .store
                    .bind_episode_claims_attempt_for_wanted_ids(
                        trial_att.subscription_id,
                        &unit_ids,
                        trial_att.id,
                    )
                    .await?;
            }
        }

        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: trial_att.subscription_id,
                event_type: "pt_trial_promoted".into(),
                summary: format!(
                    "试用 PT 源 {} 已产生有效增长并正式晋升",
                    trial_att.info_hash
                ),
                ..Default::default()
            })
            .await;
        Ok(true)
    }

    async fn fail_trial_and_restore_original(
        &self,
        trial_att: &mut SubscriptionAttemptRow,
        reason: &str,
    ) -> Result<()> {
        trial_att.status = "failed".into();
        trial_att.blacklisted = true;
        trial_att.failure_reason = reason.to_owned();
        self.store.save_subscription_attempt(trial_att).await?;

        if let Some(old_id) = trial_att.replaced_attempt_id
            && let Some(mut old_att) = self.store.get_subscription_attempt(old_id).await?
            && old_att.status == "replacement_pending"
        {
            old_att.status = "active".into();
            self.store.save_subscription_attempt(&old_att).await?;
        }
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: trial_att.subscription_id,
                event_type: "pt_trial_failed".into(),
                summary: format!("并行试用源失败已拉黑（{reason}）"),
                ..Default::default()
            })
            .await;
        Ok(())
    }

    async fn cancel_sibling_trials(
        &self,
        orig: &SubscriptionAttemptRow,
        backend: &dyn PtDeliveryBackend,
    ) -> Result<Vec<i64>> {
        let trials = self
            .store
            .list_attempts_by_statuses(Some("pt_upload"), &["trial"])
            .await?;
        let mut cancelled_ids = Vec::new();
        for mut tr in trials {
            if tr.replaced_attempt_id != Some(orig.id) {
                continue;
            }
            let same_as_orig = !orig.info_hash.is_empty()
                && !tr.info_hash.is_empty()
                && tr.info_hash.eq_ignore_ascii_case(&orig.info_hash);
            let (can_del, _retain_reason) = self.can_safely_delete_torrent(&tr, Some(orig)).await?;
            if !same_as_orig
                && can_del
                && !tr.info_hash.is_empty()
                && !tr.downloader_id.is_empty()
                && let Err(e) = backend
                    .delete_tasks(&tr.downloader_id, std::slice::from_ref(&tr.info_hash), true)
                    .await
            {
                tracing::warn!(
                    attempt_id = tr.id,
                    downloader_id = %tr.downloader_id,
                    info_hash = %tr.info_hash,
                    error = %e,
                    "failed to delete sibling trial torrent after original completed"
                );
            }
            tr.status = "cancelled".into();
            tr.blacklisted = false;
            tr.failure_reason = "原种先完成，取消并行试用源".into();
            self.store.save_subscription_attempt(&tr).await?;
            cancelled_ids.push(tr.id);
        }
        Ok(cancelled_ids)
    }

    async fn fallback_stalled_pt_attempt(
        &self,
        att: &mut SubscriptionAttemptRow,
        unit_ids: &[i64],
        stalled: ChronoDuration,
        backend: &dyn PtDeliveryBackend,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let mins = stalled.num_minutes();
        att.blacklisted = true;
        let (can_del, retain_reason) = self.can_safely_delete_torrent(att, None).await?;
        if can_del && !att.info_hash.is_empty() && !att.downloader_id.is_empty() {
            match backend
                .delete_tasks(
                    &att.downloader_id,
                    std::slice::from_ref(&att.info_hash),
                    true,
                )
                .await
            {
                Ok(()) => {
                    att.status = "failed".into();
                    att.failure_reason =
                        format!("PT 任务持续停滞 {mins} 分钟且无备用种，已清理并拉黑回退");
                }
                Err(e) => {
                    tracing::warn!(
                        attempt_id = att.id,
                        downloader_id = %att.downloader_id,
                        info_hash = %att.info_hash,
                        error = %e,
                        "stalled fallback failed to delete PT torrent; marking retained"
                    );
                    att.status = "retained".into();
                    att.failure_reason =
                        format!("PT 任务持续停滞 {mins} 分钟已拉黑回退，但清理种子失败: {e}");
                }
            }
        } else {
            att.status = "retained".into();
            att.failure_reason = format!("PT 任务停滞 {mins} 分钟已拉黑回退（{retain_reason}）");
        }
        self.store.save_subscription_attempt(att).await?;
        let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
        self.release_wanted_units_safely(unit_ids, (att.id > 0).then_some(att.id), now)
            .await?;
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: att.subscription_id,
                event_type: "pt_stalled_fallback".into(),
                dedupe_key: format!("stalled_fallback:{}:{}", att.subscription_id, att.id),
                summary: att.failure_reason.clone(),
                ..Default::default()
            })
            .await;
        Ok(())
    }

    async fn can_safely_delete_torrent(
        &self,
        old_att: &SubscriptionAttemptRow,
        new_att: Option<&SubscriptionAttemptRow>,
    ) -> Result<(bool, String)> {
        if !old_att.owned_by_hexgate {
            return Ok((false, "非 Hexgate 创建的任务（保留不做删除）".into()));
        }
        if self.config.seed_guard.respect_hr {
            let cand_row = if let Some(cand_id) = old_att.candidate_id {
                self.store.get_resource_candidate(cand_id).await?
            } else if !old_att.candidate_fingerprint.trim().is_empty() {
                self.store
                    .get_resource_candidate_by_fingerprint(&old_att.candidate_fingerprint)
                    .await?
            } else {
                None
            };
            match cand_row {
                None if old_att.delivery_method.eq_ignore_ascii_case("pt_upload") => {
                    return Ok((false, "无法核验 H&R 候选记录，保守保留旧种防止违规".into()));
                }
                Some(c) if c.hit_and_run == Some(true) => {
                    return Ok((false, "命中 H&R 保种护栏，保留旧种防止违规".into()));
                }
                _ => {}
            }
        }
        if let Some(na) = new_att
            && !old_att.info_hash.is_empty()
            && old_att.info_hash.eq_ignore_ascii_case(&na.info_hash)
        {
            return Ok((false, "新旧任务共享同一 info_hash，禁止删除".into()));
        }
        if !old_att.downloader_id.trim().is_empty()
            && !old_att.info_hash.trim().is_empty()
            && self
                .store
                .has_other_live_pt_attempt_for_hash(
                    &old_att.downloader_id,
                    &old_att.info_hash,
                    old_att.id,
                )
                .await?
        {
            return Ok((
                false,
                "存在其他活跃或保种中的订阅任务共享同一 info_hash，禁止删除".into(),
            ));
        }
        Ok((true, String::new()))
    }

    async fn try_cleanup_seed_guarded_attempt(
        &self,
        att: &mut SubscriptionAttemptRow,
        backend: &dyn PtDeliveryBackend,
    ) -> Result<bool> {
        let (can_del, reason) = self.can_safely_delete_torrent(att, None).await?;
        if !can_del {
            att.status = "retained".into();
            att.failure_reason = reason;
            self.store.save_subscription_attempt(att).await?;
            return Ok(false);
        }
        let Some(task) = backend
            .get_torrent(&att.downloader_id, &att.info_hash, false)
            .await?
        else {
            att.status = "imported".into();
            self.store.save_subscription_attempt(att).await?;
            return Ok(true);
        };
        let min_hours = if self.config.seed_guard.min_seed_hours > 0 {
            i64::from(self.config.seed_guard.min_seed_hours)
        } else {
            72
        };
        let min_ratio = if self.config.seed_guard.min_seed_ratio > 0.0 {
            self.config.seed_guard.min_seed_ratio
        } else {
            1.0
        };
        if task.seeding_time_sec < min_hours * 3600 || task.ratio < min_ratio {
            return Ok(false);
        }
        backend
            .delete_tasks(
                &att.downloader_id,
                std::slice::from_ref(&att.info_hash),
                true,
            )
            .await?;
        att.status = "imported".into();
        self.store.save_subscription_attempt(att).await?;
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: att.subscription_id,
                event_type: "pt_seed_guard_cleaned".into(),
                summary: format!(
                    "满足保种要求（做种 {:.1}h / 分享率 {:.2}），已自动清理本地做种文件",
                    (task.seeding_time_sec as f64) / 3600.0,
                    task.ratio
                ),
                ..Default::default()
            })
            .await;
        Ok(true)
    }

    async fn handle_completed_pt_attempt(
        &self,
        att: &mut SubscriptionAttemptRow,
        sub: &SubscriptionRow,
        task: &PtTorrentStatus,
        backend: &dyn PtDeliveryBackend,
        now: DateTime<Utc>,
        report: &mut PtPollReport,
    ) -> Result<Option<i64>> {
        let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
            return Ok(None);
        };
        if is_attempt_terminal_or_uploading(&latest.status) {
            *att = latest;
            return Ok(None);
        }
        *att = latest;
        if !task.save_path.is_empty() && att.save_path.is_empty() {
            att.save_path = task.save_path.clone();
        }

        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(None);
        };
        let full_task = backend
            .get_torrent(&att.downloader_id, &att.info_hash, true)
            .await?
            .unwrap_or_else(|| task.clone());

        let save_path = if !full_task.save_path.is_empty() {
            full_task.save_path.clone()
        } else {
            att.save_path.clone()
        };
        if !save_path.is_empty() {
            let landing = backend
                .check_local_landing_dir(&att.downloader_id, &save_path)
                .await?;
            if !landing.readable {
                self.record_landing_brake_notice(att, &landing).await?;
                att.next_upload_retry = Some((now + ChronoDuration::minutes(10)).to_rfc3339());
                att.failure_reason = landing.reason;
                self.store.save_subscription_attempt(att).await?;
                report.dir_landing_braked += 1;
                return Ok(None);
            }
            let _ = self.resolve_landing_brake_notice(att, &landing).await;
        }

        let unit_ids: Vec<i64> = serde_json::from_str(&att.units_json).unwrap_or_default();
        let active_units: Vec<SubscriptionWantedItemRow> = self
            .load_wanted_by_ids(&unit_ids)
            .await?
            .into_iter()
            .filter(|u| u.status != "fulfilled")
            .collect();
        let active_unit_ids: Vec<i64> = active_units.iter().map(|u| u.id).collect();
        let locked_ctx = self.build_locked_media_context(sub, &media, &active_units);

        // Leave `stage_dir` empty when `config.staging_dir` is unset so the delivery backend
        // places staging under `<local_save_root>/.hexgate-staging` on the same filesystem
        // (enabling zero-copy hardlinks instead of copying multi-GB files onto container rootfs).
        let stage_dir = self.config.staging_dir.trim().to_owned();
        let selected_indexes: Vec<i64> =
            serde_json::from_str(&att.selected_files_json).unwrap_or_default();
        if !selected_indexes.is_empty() && full_task.files.is_empty() {
            let msg = "下载器未返回种子文件列表，拒绝在挑集模式下退回全量上传，等待下次轮询重试";
            att.next_upload_retry = Some((now + ChronoDuration::minutes(2)).to_rfc3339());
            att.failure_reason = msg.into();
            self.store.save_subscription_attempt(att).await?;
            report.warnings.push(format!("尝试 #{}: {msg}", att.id));
            return Ok(None);
        }
        let target_storage = if !sub.target_storage_id.trim().is_empty() {
            sub.target_storage_id.trim().to_owned()
        } else {
            att.target_storage_id.clone()
        };

        let Some(latest) = self.store.get_subscription_attempt(att.id).await? else {
            return Ok(None);
        };
        if is_attempt_terminal_or_uploading(&latest.status) {
            *att = latest;
            return Ok(None);
        }
        *att = latest;
        if !save_path.is_empty() && att.save_path.is_empty() {
            att.save_path = save_path.clone();
        }

        att.stage_local_path = stage_dir.clone();
        att.status = "uploading".into();
        self.store.save_subscription_attempt(att).await?;

        let has_upgrade = self.any_unit_has_upgrade(&active_unit_ids).await?;
        let upload_res = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: att.id,
                storage_id: target_storage.clone(),
                downloader_id: att.downloader_id.clone(),
                save_path,
                stage_dir,
                selected_file_indexes: selected_indexes,
                files: full_task.files,
                locked_context: locked_ctx.clone(),
                cleanup_staging: self.config.cleanup_staging_after_upload,
                overwrite_existing: has_upgrade,
            })
            .await;

        let outcome = match upload_res {
            Ok(o) => o,
            Err(e) => {
                att.upload_retry_count += 1;
                if att.upload_retry_count >= DEFAULT_MAX_PT_UPLOAD_RETRIES {
                    self.fail_and_release_attempt(
                        att,
                        &active_unit_ids,
                        &format!("PT 暂存上传连续失败 {} 次: {e}", att.upload_retry_count),
                        false,
                        now,
                    )
                    .await?;
                } else {
                    let err_lower = e.to_string().to_ascii_lowercase();
                    let is_cloud_throttle = err_lower.contains("405")
                        || err_lower.contains("429")
                        || err_lower.contains("rate limit")
                        || err_lower.contains("throttle")
                        || err_lower.contains("风控")
                        || err_lower.contains("限流")
                        || err_lower.contains("频繁")
                        || err_lower.contains("unauthorized")
                        || err_lower.contains("forbidden")
                        || err_lower.contains("auth");
                    let exp_backoff =
                        (5_i64 * (1_i64 << (att.upload_retry_count - 1).min(6))).min(240);
                    let backoff_mins = if is_cloud_throttle {
                        exp_backoff.max(30)
                    } else {
                        exp_backoff
                    };
                    att.status = "active".into();
                    att.next_upload_retry =
                        Some((now + ChronoDuration::minutes(backoff_mins)).to_rfc3339());
                    att.failure_reason = e.to_string();
                    self.store.save_subscription_attempt(att).await?;
                }
                report.warnings.push(format!("PT 暂存上传失败: {e}"));
                return Ok(None);
            }
        };

        let job_id = self
            .create_locked_pipeline_job(sub, att.id, &locked_ctx, outcome.snapshot_id, has_upgrade)
            .await?;

        att.failure_reason.clear();
        att.upload_retry_count = 0;
        att.next_upload_retry = None;
        att.remote_path = outcome.remote_path.clone();
        att.pipeline_job_id = Some(job_id);
        att.status = if self.config.seed_guard.auto_delete_after_satisfied && att.owned_by_hexgate {
            "cleanup_pending".into()
        } else {
            "imported".into()
        };
        self.store.save_subscription_attempt(att).await?;

        for mut u in active_units {
            let mut sel = load_wanted_selection_state(&self.store, u.id)
                .await?
                .unwrap_or_default();
            u.status = "organizing".into();
            u.current_storage_id = target_storage.clone();
            if !outcome.remote_path.is_empty() && !sel.upgrade_pending && !sel.part_followup_pending
            {
                u.current_file_path = outcome.remote_path.clone();
            }
            self.store.upsert_wanted_item(&u).await?;
            sel.active_attempt_id = Some(att.id);
            sel.pipeline_job_id = Some(job_id);
            save_wanted_selection_state(&self.store, u.id, Some(&sel)).await?;
        }

        let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
        let _ = self
            .store
            .release_episode_claims_by_wanted_ids(&active_unit_ids)
            .await?;
        report.staged_uploaded += 1;

        let mode_label = if outcome.used_hardlink {
            "硬链暂存"
        } else {
            "复制暂存"
        };
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: sub.id,
                event_type: "pt_uploaded_to_cloud".into(),
                summary: format!(
                    "PT 下载完成，经{mode_label}上传 {} 个文件至云盘并创建整理流水线 #{}",
                    outcome.staged_file_count, job_id
                ),
                ..Default::default()
            })
            .await;

        Ok(Some(job_id))
    }

    // -------------------------------------------------------------------------
    // Poll 3: Organizing Wanted -> Fulfill + Wash Deletion w/ Failure Rollback
    // -------------------------------------------------------------------------

    pub async fn poll_organizing_wanted(
        &self,
        backend: &dyn WashCleanupBackend,
        now: DateTime<Utc>,
    ) -> Result<OrganizingPollReport> {
        let mut report = OrganizingPollReport::default();
        let items = self.store.list_wanted_by_status("organizing", 200).await?;
        if items.is_empty() {
            return Ok(report);
        }

        struct MissingNormalUnit {
            subscription_id: i64,
            attempt_id: Option<i64>,
            unit_label: String,
        }

        let mut inspected_cache: HashMap<i64, PipelineJobInspection> = HashMap::new();
        let mut touched_subs = HashSet::new();
        let mut job_fulfilled_count: HashMap<i64, usize> = HashMap::new();
        let mut missing_normal_by_job: HashMap<i64, Vec<MissingNormalUnit>> = HashMap::new();
        let now_str = now.to_rfc3339();

        for mut w in items {
            let Some(sub) = self.store.get_subscription(w.subscription_id).await? else {
                continue;
            };
            if sub.status == "paused" {
                continue;
            }
            let sel = load_wanted_selection_state(&self.store, w.id).await?;
            let Some(job_id) = sel.as_ref().and_then(|s| s.pipeline_job_id) else {
                continue;
            };
            report.checked += 1;

            let insp = if let Some(cached) = inspected_cache.get(&job_id) {
                cached.clone()
            } else {
                match backend.inspect_pipeline_job(job_id).await {
                    Ok(fetched) => {
                        inspected_cache.insert(job_id, fetched.clone());
                        fetched
                    }
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("查询整理流水线 #{job_id} 状态失败: {e}"));
                        continue;
                    }
                }
            };

            let status_norm = insp.status.trim().to_ascii_lowercase();
            match status_norm.as_str() {
                "succeeded" | "done" => {
                    let picked_path = pick_organized_path(&w, &insp);
                    if insp.used_organizer && picked_path.is_empty() {
                        // Organizer succeeded globally but produced no file matching this unit!
                        // Zero-loss rollback for wash / part-followup.
                        let is_upgrade = sel.as_ref().is_some_and(|s| s.upgrade_pending);
                        let is_part_followup =
                            sel.as_ref().is_some_and(|s| s.part_followup_pending);
                        if is_upgrade || is_part_followup {
                            self.rollback_organizing_unit(
                                &mut w,
                                sel.as_ref(),
                                &format!(
                                    "整理流水线 #{job_id} 未产出匹配文件，中止旧文件回收并无损回退"
                                ),
                                true,
                                false,
                                &mut report,
                            )
                            .await?;
                            touched_subs.insert(w.subscription_id);
                            continue;
                        }

                        // Normal unit: only revert this missing unit itself and defer shared attempt
                        // blacklisting until all units for `job_id` have been evaluated (aligns with
                        // Go `upgrade.go:173-204, 266-298`).
                        w.status = "wanted".into();
                        w.current_file_path.clear();
                        w.active_info_hash.clear();
                        self.store.upsert_wanted_item(&w).await?;
                        save_wanted_selection_state(&self.store, w.id, None).await?;
                        let _ = self.release_unit_episode_claims(&w).await?;
                        report.normal_reverted += 1;
                        touched_subs.insert(w.subscription_id);

                        let unit_label = if w.kind.eq_ignore_ascii_case("movie")
                            && w.season_number == 0
                            && w.episode_number == 0
                        {
                            "电影".into()
                        } else {
                            format!("S{:02}E{:02}", w.season_number, w.episode_number)
                        };
                        missing_normal_by_job
                            .entry(job_id)
                            .or_default()
                            .push(MissingNormalUnit {
                                subscription_id: w.subscription_id,
                                attempt_id: sel.as_ref().and_then(|s| s.active_attempt_id),
                                unit_label,
                            });
                        continue;
                    }

                    let new_path = if !picked_path.is_empty() {
                        picked_path.clone()
                    } else {
                        w.current_file_path.clone()
                    };

                    // Wash / upgrade deletion (ONLY after new file is verified!)
                    let mut pending_del_id = 0_i64;
                    let mut wash_cleanup_err: Option<String> = None;
                    if let Some(ref s) = sel
                        && s.upgrade_pending
                        && !s.upgrade_from_file_path.trim().is_empty()
                        && !new_path.trim().is_empty()
                        && !same_cloud_path(&s.upgrade_from_file_path, &new_path)
                    {
                        let storage_id = if !s.upgrade_from_storage_id.trim().is_empty() {
                            s.upgrade_from_storage_id.clone()
                        } else {
                            w.current_storage_id.clone()
                        };
                        let resolved_old_fid = resolve_wash_target_remote_file_id(
                            &self.store,
                            &storage_id,
                            &s.upgrade_from_file_path,
                        )
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                        let del_req = WashDeletionRequest {
                            storage_id: storage_id.clone(),
                            old_remote_path: s.upgrade_from_file_path.clone(),
                            old_remote_file_id: resolved_old_fid.clone(),
                            new_remote_path: new_path.clone(),
                            reason: format!(
                                "订阅洗版替换：{} -> {}",
                                s.upgrade_from_file_path, new_path
                            ),
                        };
                        match backend.enqueue_wash_deletion(&del_req).await {
                            Ok(id) => {
                                pending_del_id = if id > 0 {
                                    id
                                } else {
                                    // Also record into Stage 1B pending_deletions table with resolved remote_file_id.
                                    self.store
                                        .enqueue_pending_deletion(&PendingDeletionRow {
                                            id: 0,
                                            source: "subscription_upgrade".into(),
                                            driver_name: storage_id,
                                            remote_file_id: resolved_old_fid,
                                            remote_path: del_req.old_remote_path,
                                            local_path: String::new(),
                                            size_bytes: 0,
                                            reason: del_req.reason,
                                            status: "pending".into(),
                                            purge_after: (now
                                                + ChronoDuration::hours(
                                                    DEFAULT_WASH_PURGE_DELAY_HOURS,
                                                ))
                                            .to_rfc3339(),
                                            error_message: String::new(),
                                            created_at: String::new(),
                                            updated_at: String::new(),
                                        })
                                        .await?
                                };
                                report.wash_deletions_enqueued += 1;
                            }
                            Err(e) => {
                                // Wave 22 [D3-P1-1]: Organizer already produced a verified new_path; never
                                // rollback to old path/quality on wash cleanup enqueue error (e.g. same
                                // physical object guard or old file already overwritten/removed), otherwise
                                // it triggers an infinite wash loop (matches Go upgrade.go:219-233).
                                let warn_msg = format!(
                                    "洗版旧文件入延迟回收队列失败({}): {e}",
                                    s.upgrade_from_file_path
                                );
                                report.warnings.push(warn_msg.clone());
                                let _ = self
                                    .store
                                    .record_subscription_activity(&SubscriptionActivityRow {
                                        subscription_id: w.subscription_id,
                                        wanted_item_id: Some(w.id),
                                        event_type: "wash_cleanup_warn".into(),
                                        summary: warn_msg,
                                        ..Default::default()
                                    })
                                    .await;
                                pending_del_id = 0;
                                wash_cleanup_err = Some(e.to_string());
                            }
                        }
                    }

                    let next_sel = if let Some(ref s) = sel
                        && s.upgrade_pending
                    {
                        let reason = if let Some(ref err_msg) = wash_cleanup_err {
                            format!("洗版完成（旧文件回收登记告警，已保留新版：{err_msg}）")
                        } else if pending_del_id > 0 {
                            format!("洗版完成，旧文件已登记待清理 #{pending_del_id}")
                        } else {
                            "洗版完成".into()
                        };
                        Some(WantedSelectionState {
                            phase: "ready".into(),
                            reason,
                            pending_deletion_id: pending_del_id,
                            current_quality: s.upgrade_target_quality.clone(),
                            locked_series_key: s.locked_series_key.clone(),
                            ..Default::default()
                        })
                    } else {
                        commit_part_state_on_fulfilled(
                            sel.as_ref(),
                            &new_path,
                            now,
                            &PartFollowupOptions::default(),
                        )
                    };

                    w.status = "fulfilled".into();
                    w.current_file_path = new_path;
                    w.active_info_hash.clear();
                    w.fulfilled_at = Some(now_str.clone());
                    self.store.upsert_wanted_item(&w).await?;
                    save_wanted_selection_state(&self.store, w.id, next_sel.as_ref()).await?;
                    let _ = self.release_unit_episode_claims(&w).await?;
                    report.fulfilled += 1;
                    *job_fulfilled_count.entry(job_id).or_insert(0) += 1;
                    touched_subs.insert(w.subscription_id);

                    let ev_type = if sel.as_ref().is_some_and(|s| s.upgrade_pending) {
                        "upgrade_completed"
                    } else {
                        "organize_completed"
                    };
                    let _ = self
                        .store
                        .record_subscription_activity(&SubscriptionActivityRow {
                            subscription_id: w.subscription_id,
                            wanted_item_id: Some(w.id),
                            event_type: ev_type.into(),
                            summary: format!(
                                "S{:02}E{:02} 整理完成并标记已满足",
                                w.season_number, w.episode_number
                            ),
                            ..Default::default()
                        })
                        .await;
                }
                "failed" | "needs_review" => {
                    let msg = if insp.error_message.trim().is_empty() {
                        "媒体流水线整理失败"
                    } else {
                        insp.error_message.trim()
                    };
                    let is_snapshot_missing = insp.status == "needs_review"
                        && insp.error_code.eq_ignore_ascii_case("SNAPSHOT_MISSING");
                    self.rollback_organizing_unit(
                        &mut w,
                        sel.as_ref(),
                        msg,
                        true,
                        is_snapshot_missing,
                        &mut report,
                    )
                    .await?;
                    touched_subs.insert(w.subscription_id);
                }
                "cancelled" => {
                    self.rollback_organizing_unit(
                        &mut w,
                        sel.as_ref(),
                        "流水线已取消",
                        false,
                        false,
                        &mut report,
                    )
                    .await?;
                    touched_subs.insert(w.subscription_id);
                }
                _ => {}
            }
        }

        // Post-pass for normal units that had no organized output in succeeded pipeline jobs.
        // Multi-unit season packs with partial success must NOT blacklist the shared attempt or
        // disrupt `cleanup_pending` seed_guard cleanup.
        for (job_id, missing_units) in missing_normal_by_job {
            if missing_units.is_empty() {
                continue;
            }
            let sub_id = missing_units[0].subscription_id;
            let labels: Vec<&str> = missing_units
                .iter()
                .map(|m| m.unit_label.as_str())
                .collect();
            let label_preview = if labels.len() > 6 {
                format!("{} 等 {} 集", labels[..6].join(", "), labels.len())
            } else {
                labels.join(", ")
            };

            if job_fulfilled_count.get(&job_id).copied().unwrap_or(0) > 0 {
                let reason = format!(
                    "整理流水线 #{job_id} 部分单元未产出已整理文件（{label_preview}），已回退这些单元等待补齐"
                );
                report.warnings.push(reason.clone());
                let _ = self
                    .store
                    .record_subscription_activity(&SubscriptionActivityRow {
                        subscription_id: sub_id,
                        event_type: "organize_partial_missing".into(),
                        summary: reason,
                        ..Default::default()
                    })
                    .await;
            } else {
                let reason = format!(
                    "整理流水线 #{job_id} 完成但未产出任何匹配的已整理文件（{label_preview}），已回退待搜并拉黑本次候选"
                );
                report.warnings.push(reason.clone());
                let mut att_ids: Vec<i64> = missing_units
                    .iter()
                    .filter_map(|m| m.attempt_id.filter(|&id| id > 0))
                    .collect();
                att_ids.sort_unstable();
                att_ids.dedup();
                if att_ids.is_empty()
                    && let Ok(sub_attempts) =
                        self.store.list_subscription_attempts(sub_id, 200).await
                {
                    for att in sub_attempts {
                        if att.pipeline_job_id == Some(job_id) {
                            att_ids.push(att.id);
                        }
                    }
                }

                for att_id in att_ids {
                    if let Some(mut att) = self.store.get_subscription_attempt(att_id).await? {
                        if att.status != "cleanup_pending" {
                            att.status = "failed".into();
                        }
                        att.blacklisted = true;
                        att.failure_reason = reason.clone();
                        self.store.save_subscription_attempt(&att).await?;
                        let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
                        if att.delivery_method == "pinned_share"
                            && let Some(code) =
                                extract_pinned_share_code(&att.candidate_fingerprint)
                        {
                            let unit_ids: Vec<i64> =
                                serde_json::from_str(&att.units_json).unwrap_or_default();
                            let att_units = self.load_wanted_by_ids(&unit_ids).await?;
                            let media_kind = att_units.first().map_or("tv", |u| u.kind.as_str());
                            let keys = wanted_unit_keys(media_kind, &att_units);
                            if !keys.is_empty() {
                                let share_cache = ShareCacheManager::new(self.store.clone());
                                let _ = share_cache
                                    .record_share_no_match_skip(
                                        att.subscription_id,
                                        &code,
                                        &keys,
                                        now,
                                    )
                                    .await;
                            }
                        }
                    }
                }

                let _ = self
                    .store
                    .record_subscription_activity(&SubscriptionActivityRow {
                        subscription_id: sub_id,
                        event_type: "organize_no_matched_files".into(),
                        summary: reason,
                        ..Default::default()
                    })
                    .await;
            }
        }

        // Recompute subscription active <-> completed for touched subscriptions.
        for sub_id in touched_subs {
            let _ = self.recompute_sub_status(sub_id).await;
        }
        Ok(report)
    }

    async fn rollback_organizing_unit(
        &self,
        w: &mut SubscriptionWantedItemRow,
        sel: Option<&WantedSelectionState>,
        reason: &str,
        blacklist_attempt: bool,
        snapshot_missing: bool,
        report: &mut OrganizingPollReport,
    ) -> Result<()> {
        let mut preserved_on_snapshot_missing = false;
        if (blacklist_attempt || snapshot_missing)
            && let Some(att_id) = sel.and_then(|s| s.active_attempt_id)
            && let Some(mut att) = self.store.get_subscription_attempt(att_id).await?
        {
            // Bug 3 fix: `SNAPSHOT_MISSING` on non-pinned transfers is an internal snapshot capture
            // fault rather than a corrupt candidate; do NOT permanently blacklist the candidate,
            // keep `needs_review` status, and apply a short 6h share cooldown to avoid rapid loops.
            if snapshot_missing && att.delivery_method != "pinned_share" {
                preserved_on_snapshot_missing = true;
                if att.status != "cleanup_pending" {
                    att.status = "needs_review".into();
                }
                att.failure_reason = reason.to_owned();
                self.store.save_subscription_attempt(&att).await?;
                let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
                if let Some(code) = att
                    .info_hash
                    .trim()
                    .strip_prefix("share:")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let keys = wanted_unit_keys(&w.kind, std::slice::from_ref(w));
                    if !keys.is_empty() {
                        let share_cache = ShareCacheManager::new(self.store.clone());
                        let _ = share_cache
                            .record_share_cooldown_skip(
                                w.subscription_id,
                                code,
                                &keys,
                                Utc::now(),
                                ChronoDuration::hours(6),
                            )
                            .await;
                    }
                }
            } else if blacklist_attempt {
                if att.status != "cleanup_pending" {
                    att.status = "failed".into();
                }
                att.blacklisted = true;
                att.failure_reason = reason.to_owned();
                self.store.save_subscription_attempt(&att).await?;
                let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
                // D3-P1-4: Record per-unit skip for failed/blacklisted pinned shares so the
                // 7-day skip table avoids redundant remote listings without blocking sibling episodes.
                if att.delivery_method == "pinned_share"
                    && let Some(code) = extract_pinned_share_code(&att.candidate_fingerprint)
                {
                    let keys = wanted_unit_keys(&w.kind, std::slice::from_ref(w));
                    if !keys.is_empty() {
                        let share_cache = ShareCacheManager::new(self.store.clone());
                        let _ = share_cache
                            .record_share_no_match_skip(w.subscription_id, &code, &keys, Utc::now())
                            .await;
                    }
                }
            }
        }

        if let Some(s) = sel
            && s.upgrade_pending
            && (s.upgrade_from_quality.is_some() || !s.upgrade_from_file_path.trim().is_empty())
        {
            // Zero-loss wash rollback: restore previous fulfilled file & quality snapshot untouched.
            w.status = "fulfilled".into();
            w.current_storage_id = s.upgrade_from_storage_id.clone();
            w.current_file_path = s.upgrade_from_file_path.clone();
            self.store.upsert_wanted_item(w).await?;
            let restored = WantedSelectionState {
                current_quality: s.upgrade_from_quality.clone(),
                locked_series_key: s.locked_series_key.clone(),
                ..Default::default()
            };
            save_wanted_selection_state(&self.store, w.id, Some(&restored)).await?;
            let _ = self.release_unit_episode_claims(w).await?;
            report.wash_reverted += 1;
            let summary = if preserved_on_snapshot_missing {
                format!(
                    "洗版快照缺失（{reason}），已无损回退保留原云端版本且未拉黑该候选（收件箱残留文件需人工核查）"
                )
            } else {
                format!("洗版失败（{reason}），已无损回退保留原云端版本")
            };
            let _ = self
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: w.subscription_id,
                    wanted_item_id: Some(w.id),
                    event_type: "upgrade_failed_reverted".into(),
                    summary,
                    ..Default::default()
                })
                .await;
            return Ok(());
        }

        if let Some(s) = sel
            && s.part_followup_pending
        {
            let restored = revert_part_followup_state(s);
            w.status = "fulfilled".into();
            self.store.upsert_wanted_item(w).await?;
            save_wanted_selection_state(&self.store, w.id, restored.as_ref()).await?;
            let _ = self.release_unit_episode_claims(w).await?;
            report.normal_reverted += 1;
            let _ = self
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: w.subscription_id,
                    wanted_item_id: Some(w.id),
                    event_type: "part_followup_failed_reverted".into(),
                    summary: format!("同集分片整理失败（{reason}），已无损保留已有分片"),
                    ..Default::default()
                })
                .await;
            return Ok(());
        }

        w.status = "wanted".into();
        w.current_file_path.clear();
        w.active_info_hash.clear();
        self.store.upsert_wanted_item(w).await?;
        save_wanted_selection_state(&self.store, w.id, None).await?;
        let _ = self.release_unit_episode_claims(w).await?;
        report.normal_reverted += 1;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Poll 4: Stuck Delivery Recovery (Claims + Blacklist + Share Skips)
    // -------------------------------------------------------------------------

    pub async fn recover_stuck_deliveries(
        &self,
        stuck_after_mins: i64,
        now: DateTime<Utc>,
    ) -> Result<StuckRecoveryReport> {
        let mut report = StuckRecoveryReport {
            expired_claims_released: self.store.release_expired_episode_claims().await?,
            ..Default::default()
        };
        let threshold = ChronoDuration::minutes(stuck_after_mins.max(1));
        let share_cache = ShareCacheManager::new(self.store.clone());

        // 1. Recover stuck `submitting` attempts past threshold.
        // Skip `pt_upload` here so `poll_pt_attempts` owns PT submitting timeout & torrent cleanup.
        let submitting = self
            .store
            .list_attempts_by_statuses(None, &["submitting"])
            .await?;
        for mut att in submitting {
            if att.delivery_method == "pt_upload" {
                continue;
            }
            let created = parse_compat_timestamp(&att.created_at).unwrap_or(now);
            if now - created < threshold {
                continue;
            }
            let unit_ids: Vec<i64> = serde_json::from_str(&att.units_json).unwrap_or_default();
            self.fail_and_release_attempt(
                &mut att,
                &unit_ids,
                "投递提交阶段超时卡死，已自动释放并拉黑防死循环",
                true,
                now,
            )
            .await?;
            report.stuck_attempts_recovered += 1;

            // If bad candidate came from a 115 share, also write it to `subscription_share_skips`.
            let share_code = extract_115_share_code(&att.remote_path)
                .or_else(|| {
                    att.candidate_fingerprint
                        .strip_prefix("pinned:")
                        .map(str::to_owned)
                })
                .or_else(|| {
                    att.candidate_fingerprint
                        .strip_prefix("115:")
                        .map(str::to_owned)
                });
            if let Some(code) = share_code.filter(|s| !s.is_empty()) {
                let units = self.load_wanted_by_ids(&unit_ids).await?;
                let media_kind = units.first().map(|u| u.kind.as_str()).unwrap_or("tv");
                let keys = wanted_unit_keys(media_kind, &units);
                if !keys.is_empty() {
                    share_cache
                        .record_share_no_match_skip(att.subscription_id, &code, &keys, now)
                        .await?;
                    report.share_skips_recorded += 1;
                }
            }

            let _ = self
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: att.subscription_id,
                    event_type: "stuck_delivery_recovered".into(),
                    dedupe_key: format!("stuck_att:{}:{}", att.subscription_id, att.id),
                    summary: format!(
                        "超时卡死投递 #{} 已回收并拉黑，释放 {} 个单元重新寻源",
                        att.id,
                        unit_ids.len()
                    ),
                    ..Default::default()
                })
                .await;
        }

        // 1b. Recover PT attempts stuck in `uploading` past a generous upload timeout (120m+)
        //     so crash/restart or hung cloud uploads never permanently deadlock their episodes.
        let upload_threshold = ChronoDuration::minutes(stuck_after_mins.max(120));
        let uploading = self
            .store
            .list_attempts_by_statuses(Some("pt_upload"), &["uploading"])
            .await?;
        for mut att in uploading {
            let last_ts = parse_compat_timestamp(&att.updated_at)
                .or_else(|| parse_compat_timestamp(&att.created_at))
                .unwrap_or(now);
            if now - last_ts < upload_threshold {
                continue;
            }
            att.status = "active".into();
            att.next_upload_retry = None;
            self.store.save_subscription_attempt(&att).await?;
            report.stuck_attempts_recovered += 1;
            let _ = self
                .store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: att.subscription_id,
                    event_type: "stuck_upload_recovered".into(),
                    dedupe_key: format!("stuck_upload:{}:{}", att.subscription_id, att.id),
                    summary: format!(
                        "PT 上传任务 #{} 超时卡死在 uploading 状态，已重置为 active 重新接管",
                        att.id
                    ),
                    ..Default::default()
                })
                .await;
        }

        // 2. Recover ONLY truly orphaned `grabbed` wanted items stuck past threshold.
        //    NEVER reset items owned by an active in-flight attempt (`active`, `trial`,
        //    `replacement_pending`, `uploading`, `cleanup_pending`, fresh `submitting`)
        //    or linked to an active non-terminal `MediaPipelineJobRow`!
        let inflight_statuses = [
            "submitting",
            "active",
            "trial",
            "replacement_pending",
            "uploading",
            "cleanup_pending",
        ];
        let active_attempts = self
            .store
            .list_attempts_by_statuses(None, &inflight_statuses)
            .await?;
        let mut protected_wanted_ids: HashSet<i64> = HashSet::new();
        let mut active_attempt_ids: HashSet<i64> = HashSet::new();
        for att in &active_attempts {
            active_attempt_ids.insert(att.id);
            if let Ok(uids) = serde_json::from_str::<Vec<i64>>(&att.units_json) {
                protected_wanted_ids.extend(uids);
            }
        }

        let grabbed = self.store.list_wanted_by_status("grabbed", 200).await?;
        let mut stale_ids = Vec::new();
        for w in grabbed {
            let updated = parse_compat_timestamp(&w.updated_at).unwrap_or(now);
            if now - updated < threshold {
                continue;
            }
            if protected_wanted_ids.contains(&w.id) {
                continue;
            }
            if let Some(sel) = load_wanted_selection_state(&self.store, w.id).await? {
                if let Some(att_id) = sel.active_attempt_id {
                    if active_attempt_ids.contains(&att_id) {
                        continue;
                    }
                    if let Ok(Some(att)) = self.store.get_subscription_attempt(att_id).await
                        && inflight_statuses.contains(&att.status.as_str())
                    {
                        continue;
                    }
                }
                if let Some(job_id) = sel.pipeline_job_id
                    && let Ok(Some(job)) = self.store.get_media_pipeline_job(job_id).await
                    && !matches!(
                        job.status.trim().to_ascii_lowercase().as_str(),
                        "succeeded" | "done" | "failed" | "cancelled" | "completed"
                    )
                {
                    continue;
                }
            }
            stale_ids.push(w.id);
        }
        if !stale_ids.is_empty() {
            self.release_wanted_units_safely(&stale_ids, None, now)
                .await?;
            let _ = self
                .store
                .release_episode_claims_by_wanted_ids(&stale_ids)
                .await?;
            report.orphaned_grabbed_recovered = stale_ids.len();
        }

        Ok(report)
    }

    // -------------------------------------------------------------------------
    // Shared Internal Helpers
    // -------------------------------------------------------------------------

    async fn bind_existing_episode_claims_to_attempt(
        &self,
        subscription_id: i64,
        media: &MediaItemRow,
        matched_units: &[SubscriptionWantedItemRow],
        attempt_id: i64,
        task_id: &str,
    ) -> Result<u64> {
        if attempt_id <= 0 || matched_units.is_empty() {
            return Ok(0);
        }
        let active_claims = self
            .store
            .list_active_episode_claims(Some(subscription_id), 500)
            .await?;
        if active_claims.is_empty() {
            return Ok(0);
        }

        let is_movie = media.kind.eq_ignore_ascii_case("movie");
        let movie_tmdb_scope = format!("tmdb:{}", media.tmdb_id);
        let movie_sub_scope = format!("sub:{subscription_id}");
        let mut claim_ids = Vec::new();

        for u in matched_units {
            let tmdb_scope = format!("tmdb:{}:s{}", media.tmdb_id, u.season_number);
            let sub_scope = episode_claim_scope_key(subscription_id, u.season_number);
            let media_scope = format!("media:{}:s{}", media.id, u.season_number);
            let season_suffix = format!(":s{}", u.season_number);
            let is_movie_unit = is_movie && u.season_number == 0 && u.episode_number == 0;

            for c in &active_claims {
                if c.episode != u.episode_number {
                    continue;
                }
                let scope_matches = c.scope_key == tmdb_scope
                    || c.scope_key == sub_scope
                    || c.scope_key == media_scope
                    || c.scope_key.ends_with(&season_suffix)
                    || (is_movie_unit
                        && (c.scope_key == movie_tmdb_scope
                            || c.scope_key == movie_sub_scope
                            || c.scope_key.ends_with(":movie")));
                if scope_matches {
                    claim_ids.push(c.id);
                }
            }
        }

        claim_ids.sort_unstable();
        claim_ids.dedup();
        if claim_ids.is_empty() {
            return Ok(0);
        }
        self.store
            .bind_episode_claims_attempt(&claim_ids, attempt_id, task_id)
            .await
    }

    async fn release_unit_episode_claims(&self, w: &SubscriptionWantedItemRow) -> Result<u64> {
        let mut released = self
            .store
            .release_episode_claims_by_wanted_ids(&[w.id])
            .await?;
        let active = self
            .store
            .list_active_episode_claims(Some(w.subscription_id), 500)
            .await?;
        let season_suffix = format!(":s{}", w.season_number);
        let is_movie_unit =
            w.kind.eq_ignore_ascii_case("movie") && w.season_number == 0 && w.episode_number == 0;
        let sub_scope = format!("sub:{}", w.subscription_id);
        for c in active {
            if c.episode != w.episode_number {
                continue;
            }
            let scope_matches = c.scope_key.ends_with(&season_suffix)
                || (is_movie_unit
                    && (c.scope_key == sub_scope
                        || c.scope_key.ends_with(":movie")
                        || c.scope_key.starts_with("tmdb:")));
            if scope_matches {
                self.store
                    .release_episode_claim(&c.scope_key, c.episode)
                    .await?;
                released += 1;
            }
        }
        Ok(released)
    }

    async fn load_wanted_by_ids(&self, ids: &[i64]) -> Result<Vec<SubscriptionWantedItemRow>> {
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if let Some(w) = self.store.get_wanted_item(id).await? {
                out.push(w);
            }
        }
        Ok(out)
    }

    async fn all_units_fulfilled(&self, unit_ids: &[i64]) -> Result<bool> {
        let units = self.load_wanted_by_ids(unit_ids).await?;
        Ok(!units.is_empty() && units.iter().all(|u| u.status == "fulfilled"))
    }

    async fn any_unit_has_upgrade(&self, unit_ids: &[i64]) -> Result<bool> {
        for &id in unit_ids {
            if let Some(sel) = load_wanted_selection_state(&self.store, id).await?
                && sel.upgrade_pending
                && !sel.part_followup_pending
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn fail_and_release_attempt(
        &self,
        att: &mut SubscriptionAttemptRow,
        unit_ids: &[i64],
        reason: &str,
        blacklist: bool,
        now: DateTime<Utc>,
    ) -> Result<()> {
        att.status = "failed".into();
        att.blacklisted = att.blacklisted || blacklist;
        att.failure_reason = reason.to_owned();
        self.store.save_subscription_attempt(att).await?;
        let _ = self.store.release_episode_claims_by_attempt(att.id).await?;
        self.release_wanted_units_safely(unit_ids, (att.id > 0).then_some(att.id), now)
            .await
    }

    async fn release_wanted_units_safely(
        &self,
        unit_ids: &[i64],
        expected_attempt_id: Option<i64>,
        _now: DateTime<Utc>,
    ) -> Result<()> {
        let expected_attempt_job_id = match expected_attempt_id {
            Some(att_id) => self
                .store
                .get_subscription_attempt(att_id)
                .await?
                .and_then(|a| a.pipeline_job_id),
            None => None,
        };
        for &id in unit_ids {
            let Some(mut w) = self.store.get_wanted_item(id).await? else {
                continue;
            };
            if w.status == "fulfilled" {
                continue;
            }
            let sel = load_wanted_selection_state(&self.store, id).await?;
            if let Some(att_id) = expected_attempt_id {
                if let Some(owner_att) = sel.as_ref().and_then(|s| s.active_attempt_id)
                    && owner_att != att_id
                {
                    tracing::debug!(
                        wanted_id = id,
                        expected_attempt_id = att_id,
                        owner_attempt_id = owner_att,
                        wanted_status = %w.status,
                        "skipping wanted release because unit is now owned by another attempt"
                    );
                    continue;
                }
                if w.status == "organizing"
                    && let Some(unit_job_id) = sel.as_ref().and_then(|s| s.pipeline_job_id)
                    && expected_attempt_job_id != Some(unit_job_id)
                {
                    tracing::debug!(
                        wanted_id = id,
                        expected_attempt_id = att_id,
                        unit_pipeline_job_id = unit_job_id,
                        "skipping wanted release because organizing unit belongs to another pipeline job"
                    );
                    continue;
                }
            }
            if let Some(ref s) = sel
                && s.upgrade_pending
                && (s.upgrade_from_quality.is_some() || !s.upgrade_from_file_path.trim().is_empty())
            {
                w.status = "fulfilled".into();
                w.current_storage_id = s.upgrade_from_storage_id.clone();
                w.current_file_path = s.upgrade_from_file_path.clone();
                self.store.upsert_wanted_item(&w).await?;
                let restored = WantedSelectionState {
                    current_quality: s.upgrade_from_quality.clone(),
                    locked_series_key: s.locked_series_key.clone(),
                    ..Default::default()
                };
                save_wanted_selection_state(&self.store, id, Some(&restored)).await?;
                continue;
            }
            if let Some(ref s) = sel
                && s.part_followup_pending
            {
                let restored = revert_part_followup_state(s);
                w.status = "fulfilled".into();
                self.store.upsert_wanted_item(&w).await?;
                save_wanted_selection_state(&self.store, id, restored.as_ref()).await?;
                continue;
            }
            w.status = "wanted".into();
            w.active_info_hash.clear();
            self.store.upsert_wanted_item(&w).await?;
            save_wanted_selection_state(&self.store, id, None).await?;
        }
        Ok(())
    }

    async fn recompute_sub_status(&self, subscription_id: i64) -> Result<()> {
        crate::engine::SubscriptionEngine::new(self.store.clone())
            .recompute_subscription_status(subscription_id)
            .await
            .map(|_| ())
    }
}

fn is_attempt_terminal_or_uploading(status: &str) -> bool {
    matches!(
        status,
        "completed"
            | "failed"
            | "superseded"
            | "cancelled"
            | "imported"
            | "needs_review"
            | "retained"
            | "uploading"
            | "cleanup_pending"
    )
}

fn pick_organized_path(w: &SubscriptionWantedItemRow, insp: &PipelineJobInspection) -> String {
    if w.kind.eq_ignore_ascii_case("movie") {
        return insp
            .organized_files
            .first()
            .map(|(_, _, p)| p.clone())
            .unwrap_or_default();
    }
    insp.organized_files
        .iter()
        .find(|(s, e, _)| *s == w.season_number && *e == w.episode_number)
        .map(|(_, _, p)| p.clone())
        .unwrap_or_default()
}

fn same_cloud_path(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.trim()
            .replace('\\', "/")
            .trim_matches('/')
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn extract_pinned_share_code(fingerprint: &str) -> Option<String> {
    let rest = fingerprint.trim().strip_prefix("pinned:")?.trim();
    if rest.is_empty() {
        return None;
    }
    extract_115_share_code(rest).or_else(|| Some(rest.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ruleset::QualitySnapshot;
    use hexgate_db::Database;
    use std::sync::Mutex;

    #[test]
    fn cloud_first_router_blocks_quark_123_alipan_baidu_and_prioritizes_cloud_over_pt() {
        let caps_115 = DeliveryCapabilities::default(); // storage_provider = "115"
        let order: Vec<String> = DEFAULT_DELIVERY_ORDER.iter().map(|s| (*s).into()).collect();

        // Third-party cloud shares MUST NEVER route to 115 offline or qB/TR!
        for (url, expected_kind) in [
            (
                "https://pan.quark.cn/s/abc12345",
                ResourceLinkKind::QuarkShare,
            ),
            (
                "https://www.123pan.com/s/xyz999",
                ResourceLinkKind::Pan123Share,
            ),
            (
                "https://www.alipan.com/s/ali888",
                ResourceLinkKind::AlipanShare,
            ),
            (
                "https://pan.baidu.com/s/1bd777",
                ResourceLinkKind::BaiduShare,
            ),
        ] {
            assert_eq!(classify_resource_link(url, "cloud_share"), expected_kind);
            let cand = ResourceCandidateRow {
                fingerprint: format!("fp-{url}"),
                source_kind: "cloud_share".into(),
                download_url: url.into(),
                ..Default::default()
            };
            let (route, _) = route_candidate_delivery(&cand, &order, &caps_115, "pansou");
            assert!(
                matches!(route, DeliveryRoute::Blocked { .. }),
                "expected {url} to be blocked for 115 storage, got {route:?}"
            );
        }

        // Arbitrary HTTPS URL MUST NEVER route to 115 offline!
        let other_https = ResourceCandidateRow {
            fingerprint: "fp-http".into(),
            source_kind: "tg".into(),
            download_url: "https://example.com/page/12345".into(),
            ..Default::default()
        };
        let (route_other, _) = route_candidate_delivery(&other_https, &order, &caps_115, "tg");
        assert!(matches!(route_other, DeliveryRoute::Blocked { .. }));

        // Private PT torrent MUST route to PtUpload (never 115 offline)
        let pt_cand = ResourceCandidateRow {
            id: 1,
            fingerprint: "fp-pt".into(),
            source_kind: "torrent".into(),
            download_url: "https://tracker.example/download.php?id=9&passkey=secret".into(),
            info_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            ..Default::default()
        };
        let (route_pt, rank_pt) = route_candidate_delivery(&pt_cand, &order, &caps_115, "pt");
        assert!(matches!(route_pt, DeliveryRoute::PtUpload { .. }));

        // 115 share MUST route to CloudShare and outrank PT strictly!
        let p115_cand = ResourceCandidateRow {
            id: 2,
            fingerprint: "fp-115".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            download_url: "https://115cdn.com/s/sw3abc123?password=9x8y".into(),
            ..Default::default()
        };
        let (route_115, rank_115) =
            route_candidate_delivery(&p115_cand, &order, &caps_115, "pansou");
        assert_eq!(
            route_115,
            DeliveryRoute::CloudShare {
                provider: "115".into()
            }
        );
        assert!(rank_115 < rank_pt);

        let ranked = rank_cloud_first_candidates(
            &[
                (pt_cand, 95.0, "pt".into()),
                (p115_cand, 60.0, "pansou".into()),
            ],
            &order,
            &caps_115,
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].route.method_name(), "cloud_share");
        assert_eq!(ranked[1].route.method_name(), "pt_upload");
    }

    struct MockPtBackend {
        torrents: Mutex<HashMap<String, PtTorrentStatus>>,
        deleted: Mutex<Vec<String>>,
        landing_ok: bool,
    }

    #[async_trait]
    impl PtDeliveryBackend for MockPtBackend {
        async fn get_torrent(
            &self,
            _downloader_id: &str,
            info_hash: &str,
            _include_files: bool,
        ) -> Result<Option<PtTorrentStatus>> {
            Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
        }

        async fn add_trial_torrent(
            &self,
            _downloader_id: &str,
            _candidate: &ResourceCandidateRow,
            _selected_files: &[i64],
            _total_files: usize,
        ) -> Result<TrialTorrentSubmitResult> {
            Ok(TrialTorrentSubmitResult {
                info_hash: "trial_hash_999".into(),
                already_exists: false,
            })
        }

        async fn delete_tasks(
            &self,
            _downloader_id: &str,
            hashes: &[String],
            _delete_files: bool,
        ) -> Result<()> {
            self.deleted.lock().unwrap().extend(hashes.iter().cloned());
            Ok(())
        }

        async fn check_local_landing_dir(
            &self,
            _downloader_id: &str,
            save_path: &str,
        ) -> Result<LandingCheckResult> {
            Ok(LandingCheckResult {
                readable: self.landing_ok,
                local_dir: save_path.to_owned(),
                reason: if self.landing_ok {
                    String::new()
                } else {
                    "mount missing".into()
                },
            })
        }

        async fn stage_and_upload(
            &self,
            req: &PtStageUploadRequest,
        ) -> Result<PtStageUploadOutcome> {
            Ok(PtStageUploadOutcome {
                remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                snapshot_id: 42,
                staged_file_count: req.files.len().max(1),
                used_hardlink: true,
            })
        }
    }

    struct MockWashBackend {
        inspections: Mutex<HashMap<i64, PipelineJobInspection>>,
        fail_enqueue: bool,
        enqueued: Mutex<Vec<WashDeletionRequest>>,
    }

    #[async_trait]
    impl WashCleanupBackend for MockWashBackend {
        async fn inspect_pipeline_job(
            &self,
            pipeline_job_id: i64,
        ) -> Result<PipelineJobInspection> {
            Ok(self
                .inspections
                .lock()
                .unwrap()
                .get(&pipeline_job_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn enqueue_wash_deletion(&self, req: &WashDeletionRequest) -> Result<i64> {
            if self.fail_enqueue {
                return Err(HexError::upstream("recycle bin unavailable"));
            }
            self.enqueued.lock().unwrap().push(req.clone());
            Ok(0) // orchestrator persists into pending_deletions table
        }
    }

    #[tokio::test]
    async fn pt_season_pack_claims_cloud_landing_brake_wash_deletion_rollback_and_stuck_recovery() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Ended".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let media = store.get_media_item(media_id).await.unwrap().unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub = store.get_subscription(sub_id).await.unwrap().unwrap();

        for ep in 1..=3 {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "tv".into(),
                    season_number: 1,
                    episode_number: ep,
                    in_scope: true,
                    air_date: "2022-02-18".into(),
                    status: "wanted".into(),
                    search_attempts: 0,
                    current_file_path: String::new(),
                    current_storage_id: String::new(),
                    active_info_hash: String::new(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let wanted = store.list_wanted_items(sub_id).await.unwrap();

        // 1. Season pack atomic claim expansion
        let pack_files = vec![
            PtTorrentFile {
                index: 0,
                name: "Severance.S01E01.2160p.mkv".into(),
                size: 3_000_000_000,
                selected: true,
                progress: 0.0,
            },
            PtTorrentFile {
                index: 1,
                name: "Severance.S01E02.2160p.mkv".into(),
                size: 3_000_000_000,
                selected: true,
                progress: 0.0,
            },
        ];
        let att_pt_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-pack".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id, wanted[1].id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "pack_hash_111".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let claimed = orch
            .expand_and_claim_season_pack(
                &sub,
                &media,
                &[],
                &wanted,
                &pack_files,
                att_pt_id,
                "pack_hash_111",
                false,
            )
            .await
            .unwrap();
        assert_eq!(claimed.claimed_wanted_ids.len(), 2);
        assert_eq!(claimed.selected_file_indexes, vec![0, 1]);

        // Duplicate concurrent season pack claim must see 2 conflicts!
        let dup = orch
            .expand_and_claim_season_pack(
                &sub,
                &media,
                &[],
                &wanted,
                &pack_files,
                999,
                "other_hash",
                true,
            )
            .await
            .unwrap();
        assert_eq!(dup.conflict_count, 2);
        assert!(dup.acquired_claim_ids.is_empty());

        // 2. Cloud-first landing brake: cloud delivers S01E01 & S01E02 first -> PT brakes & deletes!
        for (idx, item) in wanted.iter().enumerate().take(2) {
            let mut u = item.clone();
            u.status = "fulfilled".into();
            u.current_file_path = format!("/tv/Severance/Season 1/S01E0{}.mkv", idx + 1);
            store.upsert_wanted_item(&u).await.unwrap();
        }
        let pt_backend = MockPtBackend {
            torrents: Mutex::new(HashMap::new()),
            deleted: Mutex::new(Vec::new()),
            landing_ok: true,
        };
        let pt_rep = orch
            .poll_pt_attempts(&pt_backend, Utc::now())
            .await
            .unwrap();
        assert_eq!(pt_rep.cloud_landing_braked, 1);
        assert_eq!(
            pt_backend.deleted.lock().unwrap().as_slice(),
            &["pack_hash_111"]
        );
        assert!(
            store
                .list_active_episode_claims(Some(sub_id), 10)
                .await
                .unwrap()
                .is_empty()
        );

        // 3. Wash deletion on organizing success + zero-loss rollback on organizing failure
        let old_snap = QualitySnapshot {
            version: 1,
            resolution: "1080p".into(),
            source_tier: "web-dl".into(),
            ..Default::default()
        };
        let new_snap = QualitySnapshot {
            version: 1,
            resolution: "2160p".into(),
            source_tier: "remux".into(),
            ..Default::default()
        };

        // Unit 0: wash succeeds -> enqueues old file into pending_deletions
        let mut u0 = store.get_wanted_item(wanted[0].id).await.unwrap().unwrap();
        u0.status = "organizing".into();
        u0.current_storage_id = "115".into();
        store.upsert_wanted_item(&u0).await.unwrap();
        save_wanted_selection_state(
            &store,
            u0.id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115".into(),
                upgrade_from_file_path: "/tv/Severance/Season 1/S01E01.1080p.mkv".into(),
                upgrade_from_quality: Some(old_snap.clone()),
                upgrade_target_quality: Some(new_snap.clone()),
                pipeline_job_id: Some(501),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // Unit 1: wash fails -> zero-loss rollback keeps old 1080p fulfilled untouched!
        let mut u1 = store.get_wanted_item(wanted[1].id).await.unwrap().unwrap();
        u1.status = "organizing".into();
        u1.current_storage_id = "115".into();
        store.upsert_wanted_item(&u1).await.unwrap();
        save_wanted_selection_state(
            &store,
            u1.id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115".into(),
                upgrade_from_file_path: "/tv/Severance/Season 1/S01E02.1080p.mkv".into(),
                upgrade_from_quality: Some(old_snap.clone()),
                upgrade_target_quality: Some(new_snap.clone()),
                pipeline_job_id: Some(502),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let mut insps = HashMap::new();
        insps.insert(
            501,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![(
                    1,
                    1,
                    "/tv/Severance/Season 1/S01E01.2160p.REMUX.mkv".into(),
                )],
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        insps.insert(
            502,
            PipelineJobInspection {
                status: "failed".into(),
                used_organizer: true,
                organized_files: vec![],
                error_code: String::new(),
                error_message: "STRM verify failed".into(),
            },
        );
        let wash_backend = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: false,
            enqueued: Mutex::new(Vec::new()),
        };

        let org_rep = orch
            .poll_organizing_wanted(&wash_backend, Utc::now())
            .await
            .unwrap();
        assert_eq!(org_rep.fulfilled, 1);
        assert_eq!(org_rep.wash_deletions_enqueued, 1);
        assert_eq!(org_rep.wash_reverted, 1);

        // Verify Unit 0 upgraded & old file queued in pending_deletions
        let u0_after = store.get_wanted_item(u0.id).await.unwrap().unwrap();
        assert_eq!(u0_after.status, "fulfilled");
        assert_eq!(
            u0_after.current_file_path,
            "/tv/Severance/Season 1/S01E01.2160p.REMUX.mkv"
        );
        let pending_dels = store.list_pending_deletions(10).await.unwrap();
        assert_eq!(pending_dels.len(), 1);
        assert_eq!(
            pending_dels[0].remote_path,
            "/tv/Severance/Season 1/S01E01.1080p.mkv"
        );

        // Verify Unit 1 rolled back with ZERO loss to original 1080p path!
        let u1_after = store.get_wanted_item(u1.id).await.unwrap().unwrap();
        assert_eq!(u1_after.status, "fulfilled");
        assert_eq!(
            u1_after.current_file_path,
            "/tv/Severance/Season 1/S01E02.1080p.mkv"
        );

        // 4. Stuck delivery recovery: stuck submitting 115 share attempt -> blacklisted + share_skips + unit restored!
        let mut u2 = store.get_wanted_item(wanted[2].id).await.unwrap().unwrap();
        u2.status = "grabbed".into();
        store.upsert_wanted_item(&u2).await.unwrap();
        let stuck_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "pinned:sw_stuck123".into(),
                units_json: serde_json::to_string(&vec![u2.id]).unwrap(),
                delivery_method: "cloud_share".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                remote_path: "https://115cdn.com/s/sw_stuck123".into(),
                status: "submitting".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let rec_rep = orch
            .recover_stuck_deliveries(10, Utc::now() + ChronoDuration::minutes(30))
            .await
            .unwrap();
        assert_eq!(rec_rep.stuck_attempts_recovered, 1);
        assert_eq!(rec_rep.share_skips_recorded, 1);
        let stuck_after = store
            .get_subscription_attempt(stuck_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stuck_after.status, "failed");
        assert!(stuck_after.blacklisted);
        let u2_after = store.get_wanted_item(u2.id).await.unwrap().unwrap();
        assert_eq!(u2_after.status, "wanted");
        let skip = store.get_share_skip(sub_id, "sw_stuck123").await.unwrap();
        assert!(skip.is_some());
    }

    struct MockOfflinePoller {
        status: OfflineTaskStatus,
    }

    #[async_trait]
    impl OfflinePoller for MockOfflinePoller {
        async fn check_cloud_offline(
            &self,
            _storage_id: &str,
            _task_id: &str,
            _remote_path: &str,
        ) -> Result<OfflineTaskStatus> {
            Ok(self.status.clone())
        }

        async fn prepare_offline_snapshot(
            &self,
            _storage_id: &str,
            _task_id: &str,
            _item_name: &str,
            locked_ctx: &LockedMediaContext,
        ) -> Result<i64> {
            locked_ctx.validate()?;
            Ok(99)
        }
    }

    #[tokio::test]
    async fn cloud_offline_poll_creates_locked_pipeline_and_handles_timeout_and_pt_trial_seed_guard()
     {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            cloud_offline_timeout_minutes: 30,
            stalled_minutes_before_replace: 15,
            stalled_minutes_before_fallback: 60,
            seed_guard: hexgate_core::SubscriptionSeedGuard {
                respect_hr: true,
                min_seed_hours: 24,
                min_seed_ratio: 1.5,
                auto_delete_after_satisfied: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                douban_id: String::new(),
                title: "盗梦空间".into(),
                original_title: "Inception".into(),
                year: 2010,
                status: "Released".into(),
                release_date: "2010-07-16".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();

        // 1. Offline completion creates locked MediaPipelineJob
        let off_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-off1".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id]).unwrap(),
                delivery_method: "cloud_offline".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                offline_task_id: "off-hash-1".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let ok_poller = MockOfflinePoller {
            status: OfflineTaskStatus {
                state: OfflineTaskState::Completed,
                item_name: "Inception.2010.2160p.mkv".into(),
                message: String::new(),
            },
        };
        let rep_ok = orch
            .poll_cloud_offline_attempts(&ok_poller, Utc::now())
            .await
            .unwrap();
        assert_eq!(rep_ok.completed, 1);
        assert_eq!(rep_ok.pipeline_jobs_created.len(), 1);
        let job = store
            .get_media_pipeline_job(rep_ok.pipeline_jobs_created[0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.identity_mode, "locked");
        assert_eq!(job.tmdb_id, 27205);
        assert_eq!(job.snapshot_id, 99);
        assert_eq!(
            store
                .get_subscription_attempt(off_att_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "imported"
        );

        // 2. Offline timeout blacklists attempt & releases wanted unit
        let off_timeout_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-off-slow".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id]).unwrap(),
                delivery_method: "cloud_offline".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                offline_task_id: "off-hash-slow".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let running_poller = MockOfflinePoller {
            status: OfflineTaskStatus {
                state: OfflineTaskState::Running,
                item_name: String::new(),
                message: String::new(),
            },
        };
        let rep_to = orch
            .poll_cloud_offline_attempts(&running_poller, Utc::now() + ChronoDuration::minutes(40))
            .await
            .unwrap();
        assert_eq!(rep_to.timed_out_or_failed, 1);
        let timed_att = store
            .get_subscription_attempt(off_timeout_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timed_att.status, "failed");
        assert!(timed_att.blacklisted);

        // 3. PT completion -> hardlink stage upload -> cleanup_pending -> seed guard holds until satisfied
        let seed_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-pt-seed".into(),
                source_kind: "pt".into(),
                title: "Inception.2010.2160p.mkv".into(),
                info_hash: "seed_hash_abc".into(),
                hit_and_run: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        let pt_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: Some(seed_cand.id),
                candidate_fingerprint: "fp-pt-seed".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "seed_hash_abc".into(),
                save_path: "/downloads/inception".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut torrents = HashMap::new();
        torrents.insert(
            "seed_hash_abc".to_owned(),
            PtTorrentStatus {
                info_hash: "seed_hash_abc".into(),
                state: "seeding".into(),
                progress: 1.0,
                downloaded_bytes: 20_000_000_000,
                download_speed: 0,
                seeding_time_sec: 3600, // 1h < 24h min_seed_hours
                ratio: 0.5,             // 0.5 < 1.5 min_seed_ratio
                save_path: "/downloads/inception".into(),
                root_name: "Inception.2010".into(),
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "Inception.2010.2160p.mkv".into(),
                    size: 20_000_000_000,
                    selected: true,
                    progress: 1.0,
                }],
            },
        );
        let pt_backend = MockPtBackend {
            torrents: Mutex::new(torrents),
            deleted: Mutex::new(Vec::new()),
            landing_ok: true,
        };
        let p1 = orch
            .poll_pt_attempts(&pt_backend, Utc::now())
            .await
            .unwrap();
        assert_eq!(p1.staged_uploaded, 1);
        assert_eq!(p1.pipeline_jobs_created.len(), 1);
        assert_eq!(
            store
                .get_subscription_attempt(pt_att_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "cleanup_pending"
        );

        // Seed guard blocks premature deletion (1h / 0.5 ratio)
        let p2 = orch
            .poll_pt_attempts(&pt_backend, Utc::now())
            .await
            .unwrap();
        assert_eq!(p2.seed_cleaned, 0);
        assert!(pt_backend.deleted.lock().unwrap().is_empty());

        // Once seed requirements met (30h / 2.0 ratio) -> seed guard deletes cleanly
        {
            let mut map = pt_backend.torrents.lock().unwrap();
            let t = map.get_mut("seed_hash_abc").unwrap();
            t.seeding_time_sec = 30 * 3600;
            t.ratio = 2.0;
        }
        let p3 = orch
            .poll_pt_attempts(&pt_backend, Utc::now())
            .await
            .unwrap();
        assert_eq!(p3.seed_cleaned, 1);
        assert_eq!(
            pt_backend.deleted.lock().unwrap().as_slice(),
            &["seed_hash_abc"]
        );
        assert_eq!(
            store
                .get_subscription_attempt(pt_att_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "imported"
        );
    }

    #[tokio::test]
    async fn directory_landing_brake_trial_swap_hr_retention_and_wash_enqueue_error_rollback() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 60,
            trial_min_bytes_growth: 1024,
            seed_guard: hexgate_core::SubscriptionSeedGuard {
                respect_hr: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 438631,
                imdb_id: "tt1160419".into(),
                douban_id: String::new(),
                title: "沙丘".into(),
                original_title: "Dune".into(),
                year: 2021,
                status: "Released".into(),
                release_date: "2021-10-22".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2021-10-22".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: "hr_old_hash".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();

        // Seed H&R candidate (old stalled) and clean alternative candidate (for trial swap)
        let hr_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-hr-old".into(),
                source_kind: "torrent".into(),
                title: "Dune.2021.2160p.WEB-DL.HEVC.CHS-OldGrp".into(),
                download_url: "https://pt.example/download.php?id=1&passkey=x".into(),
                info_hash: "hr_old_hash".into(),
                tmdb_id: 438631,
                hit_and_run: Some(true),
                seeders: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        let _alt_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-clean-alt".into(),
                source_kind: "torrent".into(),
                title: "Dune.2021.2160p.WEB-DL.HEVC.CHS-AltGrp".into(),
                download_url: "https://pt.example/download.php?id=2&passkey=x".into(),
                info_hash: "clean_alt_hash".into(),
                tmdb_id: 438631,
                hit_and_run: Some(false),
                seeders: Some(50),
                ..Default::default()
            })
            .await
            .unwrap();

        let now = Utc::now();
        let old_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: Some(hr_cand.id),
                candidate_fingerprint: "fp-hr-old".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "hr_old_hash".into(),
                save_path: "/downloads/dune".into(),
                status: "active".into(),
                stalled_since: Some((now - ChronoDuration::minutes(30)).to_rfc3339()),
                ..Default::default()
            })
            .await
            .unwrap();

        // 1. Broken host mount -> triggers directory landing brake + writes notice, NO trial swap!
        let mut tmap = HashMap::new();
        tmap.insert(
            "hr_old_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "hr_old_hash".into(),
                state: "stalledDL".into(),
                progress: 0.0,
                downloaded_bytes: 0,
                download_speed: 0,
                save_path: "/downloads/dune".into(),
                ..Default::default()
            },
        );
        let broken_backend = MockPtBackend {
            torrents: Mutex::new(tmap.clone()),
            deleted: Mutex::new(Vec::new()),
            landing_ok: false,
        };
        let r_brake = orch.poll_pt_attempts(&broken_backend, now).await.unwrap();
        assert_eq!(r_brake.dir_landing_braked, 1);
        assert_eq!(r_brake.trial_started, 0);
        let notices = store
            .list_active_subscription_notices(Some("landing_brake"))
            .await
            .unwrap();
        assert_eq!(notices.len(), 1);

        // 2. Mount fixed -> stalled attempt spawns parallel trial -> trial grows -> promotes & RETAINS H&R old torrent!
        let ok_backend = MockPtBackend {
            torrents: Mutex::new(tmap),
            deleted: Mutex::new(Vec::new()),
            landing_ok: true,
        };
        let r_start = orch.poll_pt_attempts(&ok_backend, now).await.unwrap();
        assert_eq!(r_start.trial_started, 1);
        assert_eq!(
            store
                .get_subscription_attempt(old_att_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "replacement_pending"
        );

        ok_backend.torrents.lock().unwrap().insert(
            "trial_hash_999".to_owned(),
            PtTorrentStatus {
                info_hash: "trial_hash_999".into(),
                state: "downloading".into(),
                progress: 0.25,
                downloaded_bytes: 5_000_000,
                download_speed: 1_000_000,
                save_path: "/downloads/dune".into(),
                ..Default::default()
            },
        );
        let r_prom = orch.poll_pt_attempts(&ok_backend, now).await.unwrap();
        assert_eq!(r_prom.trial_promoted, 1);
        // Because old attempt is H&R, seed guard retains it instead of deleting!
        assert!(ok_backend.deleted.lock().unwrap().is_empty());
        assert_eq!(
            store
                .get_subscription_attempt(old_att_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "retained"
        );

        // 3. Wash deletion enqueue error warns only and STILL fulfills new version (no rollback loop)!
        let mut w0 = store.get_wanted_item(wanted[0].id).await.unwrap().unwrap();
        w0.status = "organizing".into();
        store.upsert_wanted_item(&w0).await.unwrap();
        let target_q = QualitySnapshot {
            version: 1,
            resolution: "2160p".into(),
            source_tier: "remux".into(),
            ..Default::default()
        };
        save_wanted_selection_state(
            &store,
            w0.id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115".into(),
                upgrade_from_file_path: "/movies/Dune.2021.1080p.mkv".into(),
                upgrade_from_quality: Some(QualitySnapshot {
                    version: 1,
                    resolution: "1080p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                upgrade_target_quality: Some(target_q.clone()),
                pipeline_job_id: Some(808),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let mut insps = HashMap::new();
        insps.insert(
            808,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![(0, 0, "/movies/Dune.2021.2160p.REMUX.mkv".into())],
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        let failing_wash = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: true,
            enqueued: Mutex::new(Vec::new()),
        };
        let wash_rep = orch
            .poll_organizing_wanted(&failing_wash, now)
            .await
            .unwrap();
        assert_eq!(wash_rep.wash_reverted, 0);
        assert_eq!(wash_rep.fulfilled, 1);
        assert_eq!(wash_rep.wash_deletions_enqueued, 0);
        assert_eq!(wash_rep.warnings.len(), 1);
        let w0_after = store.get_wanted_item(w0.id).await.unwrap().unwrap();
        assert_eq!(w0_after.status, "fulfilled");
        assert_eq!(
            w0_after.current_file_path,
            "/movies/Dune.2021.2160p.REMUX.mkv"
        );
        let sel_after = load_wanted_selection_state(&store, w0.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel_after.phase, "ready");
        assert!(!sel_after.upgrade_pending);
        assert_eq!(sel_after.pending_deletion_id, 0);
        assert_eq!(sel_after.current_quality, Some(target_q));
    }

    #[tokio::test]
    async fn record_delivery_dispatch_closes_loop_prevents_10min_redownload_and_resolves_wash_fid()
    {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[2]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        for ep in 1..=4 {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "tv".into(),
                    season_number: 2,
                    episode_number: ep,
                    in_scope: true,
                    air_date: "2025-01-17".into(),
                    status: "wanted".into(),
                    search_attempts: 0,
                    current_file_path: String::new(),
                    current_storage_id: String::new(),
                    active_info_hash: String::new(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        // 1. Instant 115 share -> creates attempt + locked MediaPipelineJob + sets Ep1 to `organizing`
        let r_share = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(2, 1)],
                    delivery_channel: "115_share".into(),
                    candidate_fingerprint: "fp-share-e1".into(),
                    download_hash: "sw3abc123".into(),
                    remote_path: "/Inbox/Severance.S02E01.2160p.mkv".into(),
                    create_pipeline_job_for_cloud: true,
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(r_share.delivery_method, "cloud_share");
        assert_eq!(r_share.attempt_status, "imported");
        assert_eq!(r_share.wanted_status, "organizing");
        let job_id = r_share
            .pipeline_job_id
            .expect("cloud share must create pipeline job");
        let job = store.get_media_pipeline_job(job_id).await.unwrap().unwrap();
        assert_eq!(job.identity_mode, "locked");
        assert_eq!(job.tmdb_id, 95396);
        let sel_e1 = load_wanted_selection_state(&store, r_share.updated_wanted_ids[0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel_e1.pipeline_job_id, Some(job_id));
        assert_eq!(sel_e1.active_attempt_id, Some(r_share.attempt_id));

        // 2. 115 offline -> creates active attempt + sets Ep2 to `grabbed`
        let r_off = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(2, 2)],
                    delivery_channel: "115_offline".into(),
                    candidate_fingerprint: "fp-off-e2".into(),
                    offline_task_id: "off-hash-e2".into(),
                    remote_path: "/Inbox".into(),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(r_off.delivery_method, "cloud_offline");
        assert_eq!(r_off.attempt_status, "active");
        assert_eq!(r_off.wanted_status, "grabbed");

        // 3. PT downloader -> creates active attempt + sets Ep3 to `grabbed`
        let r_pt = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(2, 3)],
                    delivery_channel: "downloader:qb-1".into(),
                    candidate_fingerprint: "fp-pt-e3".into(),
                    download_hash: "deadbeef1234567890deadbeef1234567890abcd".into(),
                    save_path: "/downloads/tv".into(),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(r_pt.delivery_method, "pt_upload");
        assert_eq!(r_pt.attempt_status, "active");
        assert_eq!(r_pt.wanted_status, "grabbed");

        // 4. Orphaned grabbed item (Ep4) with NO attempt and NO pipeline job
        store
            .mark_wanted_item_grabbed(sub_id, 2, 4, "orphan-fp")
            .await
            .unwrap();

        // Advance clock by 25 minutes (> 10m stuck threshold):
        // Ep2 (active cloud_offline) and Ep3 (active pt_upload) MUST STAY `grabbed` (NO redownload loop!),
        // while truly orphaned Ep4 IS recovered back to `wanted`!
        let stuck = orch
            .recover_stuck_deliveries(
                DEFAULT_STUCK_DELIVERY_MINS,
                now + ChronoDuration::minutes(25),
            )
            .await
            .unwrap();
        assert_eq!(stuck.orphaned_grabbed_recovered, 1);

        let all_after = store.list_wanted_items(sub_id).await.unwrap();
        let status_of = |ep: i64| -> String {
            all_after
                .iter()
                .find(|w| w.episode_number == ep)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(status_of(1), "organizing");
        assert_eq!(status_of(2), "grabbed");
        assert_eq!(status_of(3), "grabbed");
        assert_eq!(status_of(4), "wanted");

        // 5. Wash completion resolves real `remote_file_id` from Stage 2A `remote_file_cache`
        store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "115-main".into(),
                parent_path: "/TV/Severance/Season 2".into(),
                path: "/TV/Severance/Season 2/Severance - S02E01 - 1080p.mkv".into(),
                file_id: "fid-old-s02e01".into(),
                parent_id: "dir-s2".into(),
                name: "Severance - S02E01 - 1080p.mkv".into(),
                is_dir: false,
                size: 2_000_000_000,
                pick_code: "pc-old-e1".into(),
                sha1: "OLDSHA1".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let e1_id = r_share.updated_wanted_ids[0];
        save_wanted_selection_state(
            &store,
            e1_id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115-main".into(),
                upgrade_from_file_path: "/TV/Severance/Season 2/Severance - S02E01 - 1080p.mkv"
                    .into(),
                upgrade_from_quality: Some(QualitySnapshot {
                    version: 1,
                    resolution: "1080p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                upgrade_target_quality: Some(QualitySnapshot {
                    version: 1,
                    resolution: "2160p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                pipeline_job_id: Some(job_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let mut insps = HashMap::new();
        insps.insert(
            job_id,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![(
                    2,
                    1,
                    "/TV/Severance/Season 2/Severance - S02E01 - 2160p.mkv".into(),
                )],
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        let wash_backend = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: false,
            enqueued: Mutex::new(Vec::new()),
        };
        let org_rep = orch
            .poll_organizing_wanted(&wash_backend, now)
            .await
            .unwrap();
        assert_eq!(org_rep.fulfilled, 1);
        assert_eq!(org_rep.wash_deletions_enqueued, 1);

        {
            let enq = wash_backend.enqueued.lock().unwrap();
            assert_eq!(enq.len(), 1);
            assert_eq!(enq[0].old_remote_file_id, "fid-old-s02e01");
        }
        let pending_dels = store.list_pending_deletions(10).await.unwrap();
        assert_eq!(pending_dels.len(), 1);
        assert_eq!(pending_dels[0].remote_file_id, "fid-old-s02e01");
    }

    #[test]
    fn named_115_accounts_external_shares_other_https_hexpool_custom_order_and_pt_selection() {
        // 1. Canonical provider normalization for named 115 accounts & third-party accounts
        for name in [
            "115",
            "115-vip",
            "115-main",
            "115_pro",
            "main-115",
            "115vip",
            "vip115",
            "p115-home",
            "open115-prod",
            "115open",
            "115pan",
        ] {
            assert_eq!(
                normalize_storage_provider(name),
                "115",
                "expected {name} to normalize to 115"
            );
            assert!(is_115_storage_provider(name));
        }
        assert_eq!(normalize_storage_provider("quark-1"), "quark");
        assert!(!is_115_storage_provider("quark-1"));
        assert_eq!(normalize_storage_provider("123pan-main"), "123");
        assert!(!is_115_storage_provider("123pan-main"));
        assert_eq!(normalize_storage_provider("alipan-vip"), "aliyun");
        assert_eq!(normalize_storage_provider("baidu-1"), "baidu");
        assert_eq!(normalize_storage_provider("server-1150"), "server-1150");
        assert!(!is_115_storage_provider("server-1150"));

        // 2. Named 115 account `"115-vip"` (even passed directly as storage_provider OR via for_storage)
        let caps_vip = DeliveryCapabilities {
            storage_provider: "115-vip".into(),
            storage_id: "115-vip".into(),
            ..Default::default()
        };
        let caps_custom_115 = DeliveryCapabilities::for_storage("my-vip-drive", Some("115"));
        assert_eq!(caps_custom_115.canonical_provider(), "115");
        assert_eq!(caps_custom_115.effective_storage_id(), "my-vip-drive");

        let default_order = effective_delivery_order(&[], &[]);

        let p115_share = ResourceCandidateRow {
            id: 10,
            fingerprint: "fp-115-share".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            download_url: "https://115cdn.com/s/sw_vip001?password=1234".into(),
            ..Default::default()
        };
        let hexpool_cand = ResourceCandidateRow {
            id: 11,
            fingerprint: "hexpool:ABCDEF0123456789ABCDEF0123456789ABCDEF01".into(),
            source_kind: "hexpool".into(),
            provider: "hexpool".into(),
            sha1: "ABCDEF0123456789ABCDEF0123456789ABCDEF01".into(),
            ..Default::default()
        };
        let pt_cand = ResourceCandidateRow {
            id: 12,
            fingerprint: "fp-pt".into(),
            source_kind: "torrent".into(),
            download_url: "https://pt.example.com/download.php?id=5&passkey=secret".into(),
            info_hash: "1111111111111111111111111111111111111111".into(),
            ..Default::default()
        };

        // Both `"115-vip"` and custom-named 115 driver route 115 share & hexpool_rapid cleanly!
        for caps in [&caps_vip, &caps_custom_115] {
            let (r_share, rank_share) =
                route_candidate_delivery(&p115_share, &default_order, caps, "pansou");
            assert_eq!(
                r_share,
                DeliveryRoute::CloudShare {
                    provider: "115".into()
                }
            );
            let (r_hp, rank_hp) =
                route_candidate_delivery(&hexpool_cand, &default_order, caps, "hexpool");
            assert_eq!(r_hp, DeliveryRoute::HexpoolRapid);
            assert!(rank_share < rank_hp);

            // External non-115 shares MUST be blocked on named 115 accounts!
            for ext_url in [
                "https://pan.quark.cn/s/quark999",
                "https://www.123865.cn/s/pan123",
                "https://www.alipan.com/s/ali123",
                "https://pan.baidu.com/s/1bd999",
            ] {
                let ext = ResourceCandidateRow {
                    fingerprint: format!("fp-{ext_url}"),
                    source_kind: "cloud_share".into(),
                    download_url: ext_url.into(),
                    ..Default::default()
                };
                let (r_ext, _) = route_candidate_delivery(&ext, &default_order, caps, "pansou");
                assert!(
                    matches!(r_ext, DeliveryRoute::Blocked { .. }),
                    "expected {ext_url} blocked on {}, got {r_ext:?}",
                    caps.effective_storage_id()
                );
            }

            // OtherHttps links (even with stray info_hash or xunlei/uc share URLs) MUST be blocked!
            for other_url in [
                "https://example.com/article/12345",
                "https://pan.xunlei.com/s/xunlei123",
                "https://drive.uc.cn/s/uc123",
                "https://cloud.189.cn/t/189abc",
            ] {
                let other = ResourceCandidateRow {
                    fingerprint: format!("fp-{other_url}"),
                    source_kind: "tg".into(),
                    download_url: other_url.into(),
                    info_hash: "2222222222222222222222222222222222222222".into(),
                    ..Default::default()
                };
                let (r_other, _) = route_candidate_delivery(&other, &default_order, caps, "tg");
                assert!(
                    matches!(r_other, DeliveryRoute::Blocked { .. }),
                    "expected OtherHttps {other_url} blocked, got {r_other:?}"
                );
            }
        }

        // 3. Quark storage allows Quark shares, blocks 115 shares and hexpool_rapid!
        let caps_quark = DeliveryCapabilities::for_storage("quark-1", None);
        let quark_cand = ResourceCandidateRow {
            fingerprint: "fp-q".into(),
            source_kind: "cloud_share".into(),
            download_url: "https://pan.quark.cn/s/quarkok".into(),
            ..Default::default()
        };
        assert_eq!(
            route_candidate_delivery(&quark_cand, &default_order, &caps_quark, "pansou").0,
            DeliveryRoute::CloudShare {
                provider: "quark".into()
            }
        );
        assert!(matches!(
            route_candidate_delivery(&p115_share, &default_order, &caps_quark, "pansou").0,
            DeliveryRoute::Blocked { .. }
        ));
        assert!(matches!(
            route_candidate_delivery(&hexpool_cand, &default_order, &caps_quark, "hexpool").0,
            DeliveryRoute::Blocked { .. }
        ));

        // 4. Custom `delivery_order`: hexpool_rapid before cloud_share, and pt_upload first
        let order_hp_first: Vec<String> = vec![
            "hexpool_rapid".into(),
            "cloud_share".into(),
            "cloud_offline".into(),
            "pt_upload".into(),
        ];
        let ranked_hp = rank_cloud_first_candidates(
            &[
                (p115_share.clone(), 95.0, "pansou".into()),
                (hexpool_cand.clone(), 70.0, "hexpool".into()),
                (pt_cand.clone(), 99.0, "pt".into()),
            ],
            &order_hp_first,
            &caps_vip,
        );
        assert_eq!(ranked_hp[0].route, DeliveryRoute::HexpoolRapid);
        assert_eq!(ranked_hp[1].route.method_name(), "cloud_share");
        assert_eq!(ranked_hp[2].route.method_name(), "pt_upload");

        let order_pt_first: Vec<String> = vec!["pt_upload".into(), "cloud_share".into()];
        let ranked_pt = rank_cloud_first_candidates(
            &[
                (p115_share.clone(), 95.0, "pansou".into()),
                (pt_cand.clone(), 50.0, "pt".into()),
            ],
            &order_pt_first,
            &caps_vip,
        );
        assert_eq!(ranked_pt[0].route.method_name(), "pt_upload");
        assert_eq!(ranked_pt[1].route.method_name(), "cloud_share");

        // 5. CandidateInput bridge (`route_candidate_input`) handles hexpool:<sha1> cleanly
        let hp_input = CandidateInput {
            fingerprint: "hexpool:deadbeef0123456789deadbeef0123456789abcd".into(),
            source_instance_id: "hexpool-1".into(),
            source_kind: "hexpool".into(),
            external_id: "hp:deadbeef".into(),
            title: "Severance.S02E01.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: String::new(),
            receive_code: String::new(),
            size_bytes: 4_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        };
        let hp_row = candidate_input_to_resource_row(&hp_input);
        assert_eq!(hp_row.source_instance_id, "hexpool-1");
        assert_eq!(hp_row.external_id, "hp:deadbeef");
        let (r_hp_in, _) = route_candidate_input(&hp_input, &order_hp_first, &caps_vip, "hexpool");
        assert_eq!(r_hp_in, DeliveryRoute::HexpoolRapid);

        // 6. Standalone PT file selection helper picks ONLY pending wanted episodes
        let media = MediaItemRow {
            id: 1,
            kind: "tv".into(),
            tmdb_id: 95396,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Severance".into(),
            original_title: "Severance".into(),
            year: 2022,
            status: "Returning Series".into(),
            release_date: "2022-02-18".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let seasons = vec![MediaSeasonRow {
            season_number: 1,
            episode_count: 4,
            ..Default::default()
        }];
        let mk_wanted = |id: i64, ep: i64| SubscriptionWantedItemRow {
            id,
            subscription_id: 7,
            media_item_id: 1,
            kind: "tv".into(),
            season_number: 1,
            episode_number: ep,
            in_scope: true,
            air_date: String::new(),
            status: "wanted".into(),
            search_attempts: 0,
            current_file_path: String::new(),
            current_storage_id: String::new(),
            active_info_hash: String::new(),
            emby_synced: false,
            grabbed_at: None,
            fulfilled_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let pending_units = vec![mk_wanted(202, 2), mk_wanted(204, 4)];
        let files = vec![
            PtTorrentFile {
                index: 0,
                name: "Severance.S01/Severance.S01E01.2160p.mkv".into(),
                size: 3_000_000_000,
                ..Default::default()
            },
            PtTorrentFile {
                index: 1,
                name: "Severance.S01/Severance.S01E02.2160p.mkv".into(),
                size: 3_000_000_000,
                ..Default::default()
            },
            PtTorrentFile {
                index: 2,
                name: "Severance.S01/Severance.S01E03.2160p.mkv".into(),
                size: 3_000_000_000,
                ..Default::default()
            },
            PtTorrentFile {
                index: 3,
                name: "Severance.S01/Severance.S01E04.2160p.mkv".into(),
                size: 3_000_000_000,
                ..Default::default()
            },
            PtTorrentFile {
                index: 4,
                name: "Severance.S01/Severance.Trailer.mkv".into(),
                size: 100_000_000,
                ..Default::default()
            },
        ];
        let sel =
            select_pt_torrent_files_for_wanted(&media, &seasons, &pending_units, &files).unwrap();
        assert_eq!(sel.selected_file_indexes, vec![1, 3]);
        assert_eq!(sel.unselected_file_indexes, vec![0, 2, 4]);
        assert_eq!(sel.matched_wanted_ids, vec![202, 204]);
    }

    #[tokio::test]
    async fn parallel_trial_replacement_enforces_policy_watchable_and_picks_highest_score() {
        use crate::ruleset::RuleSetSpec;
        use hexgate_db::SubscriptionRuleSetRow;

        struct CapturingTrialPtBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            added_fingerprints: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl PtDeliveryBackend for CapturingTrialPtBackend {
            async fn get_torrent(
                &self,
                _downloader_id: &str,
                info_hash: &str,
                _include_files: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }
            async fn add_trial_torrent(
                &self,
                _downloader_id: &str,
                candidate: &ResourceCandidateRow,
                _selected_files: &[i64],
                _total_files: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.added_fingerprints
                    .lock()
                    .unwrap()
                    .push(candidate.fingerprint.clone());
                Ok(TrialTorrentSubmitResult {
                    info_hash: "trial_hash_picked".into(),
                    already_exists: false,
                })
            }
            async fn delete_tasks(
                &self,
                _downloader_id: &str,
                _hashes: &[String],
                _delete_files: bool,
            ) -> Result<()> {
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _downloader_id: &str,
                save_path: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: save_path.to_owned(),
                    reason: String::new(),
                })
            }
            async fn stage_and_upload(
                &self,
                req: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                    snapshot_id: 10,
                    staged_file_count: 1,
                    used_hardlink: true,
                })
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 120,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                douban_id: String::new(),
                title: "盗梦空间".into(),
                original_title: "Inception".into(),
                year: 2010,
                status: "Released".into(),
                release_date: "2010-07-16".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        // Save English original_language so unsubtitled foreign releases fail `watchable()`!
        let _ = store
            .put_user_preference(
                WANTED_STATE_USER_KEY,
                &format!("media:{media_id}:meta"),
                &serde_json::to_string(&MediaIdentityMeta {
                    original_language: "en".into(),
                    ..Default::default()
                })
                .unwrap(),
            )
            .await;

        // Seed 3 PT alternatives:
        // 1. Raw unsubtitled 2160p (must be rejected by `watchable()` in smart mode)
        // 2. Non-free 2160p with Chinese sub (eligible in smart mode, rejected by `free_only` rule)
        // 3. Free 1080p with Chinese sub (lower score than #2 in smart mode, ONLY winner in `free_only` rule!)
        for row in [
            ResourceCandidateRow {
                fingerprint: "fp-raw-4k".into(),
                source_kind: "torrent".into(),
                title: "Inception.2010.2160p.UHD.BluRay.HEVC-RAW.mkv".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                download_url: "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into(),
                info_hash: "1111111111111111111111111111111111111111".into(),
                size_bytes: 20_000_000_000,
                seeders: Some(50),
                download_factor: Some(0.0),
                hit_and_run: Some(false),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-free-1080p".into(),
                source_kind: "torrent".into(),
                title: "Inception.2010.1080p.WEB-DL.HEVC.中字-FreeGrp.mkv".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                download_url: "magnet:?xt=urn:btih:2222222222222222222222222222222222222222".into(),
                info_hash: "2222222222222222222222222222222222222222".into(),
                size_bytes: 5_000_000_000,
                seeders: Some(25),
                download_factor: Some(0.0),
                hit_and_run: Some(false),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-nonfree-4k".into(),
                source_kind: "torrent".into(),
                title: "Inception.2010.2160p.REMUX.HEVC.中字-PaidGrp.mkv".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                download_url: "magnet:?xt=urn:btih:3333333333333333333333333333333333333333".into(),
                info_hash: "3333333333333333333333333333333333333333".into(),
                size_bytes: 40_000_000_000,
                seeders: Some(30),
                download_factor: Some(1.0),
                hit_and_run: Some(false),
                ..Default::default()
            },
        ] {
            store.upsert_resource_candidate(&row).await.unwrap();
        }

        // Case 1: Smart mode -> MUST reject unsubtitled raw 4K, score ALL eligible candidates, and pick 2160p REMUX over 1080p WEB-DL!
        let smart_sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: smart_sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: "0000000000000000000000000000000000000000".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let smart_wanted = store.list_wanted_items(smart_sub_id).await.unwrap();
        let smart_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: smart_sub_id,
                candidate_fingerprint: "fp-stalled-orig".into(),
                units_json: serde_json::to_string(&vec![smart_wanted[0].id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "0000000000000000000000000000000000000000".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut smart_att = store
            .get_subscription_attempt(smart_att_id)
            .await
            .unwrap()
            .unwrap();
        let smart_sub = store.get_subscription(smart_sub_id).await.unwrap().unwrap();
        let backend_smart = CapturingTrialPtBackend {
            torrents: Mutex::new(HashMap::new()),
            added_fingerprints: Mutex::new(Vec::new()),
        };
        let started = orch
            .start_parallel_trial_replacement(&mut smart_att, &smart_sub, &backend_smart, now)
            .await
            .unwrap();
        assert!(started);
        assert_eq!(
            backend_smart.added_fingerprints.lock().unwrap().as_slice(),
            &["fp-nonfree-4k"],
            "smart mode trial replacement must skip unsubtitled raw 4K and pick highest-scoring 2160p REMUX over 1080p"
        );

        // Case 2: Rule mode with `free_only = true` -> MUST reject non-free 4K and pick free 1080p!
        store.delete_subscription(smart_sub_id).await.unwrap();
        let free_rs_id = store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "free-only".into(),
                is_default: false,
                priority: 10,
                match_rules_json: "{}".into(),
                spec_json: serde_json::to_string(&RuleSetSpec {
                    free_only: true,
                    subtitle_languages: vec!["zh".into()],
                    ..Default::default()
                })
                .unwrap(),
                upgrade_enabled: false,
                upgrade_ladder_json: "[]".into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let rule_sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(free_rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: rule_sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: "0000000000000000000000000000000000000001".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let rule_wanted = store.list_wanted_items(rule_sub_id).await.unwrap();
        let rule_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: rule_sub_id,
                candidate_fingerprint: "fp-stalled-rule".into(),
                units_json: serde_json::to_string(&vec![rule_wanted[0].id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "0000000000000000000000000000000000000001".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut rule_att = store
            .get_subscription_attempt(rule_att_id)
            .await
            .unwrap()
            .unwrap();
        let rule_sub = store.get_subscription(rule_sub_id).await.unwrap().unwrap();
        let backend_rule = CapturingTrialPtBackend {
            torrents: Mutex::new(HashMap::new()),
            added_fingerprints: Mutex::new(Vec::new()),
        };
        let started_rule = orch
            .start_parallel_trial_replacement(&mut rule_att, &rule_sub, &backend_rule, now)
            .await
            .unwrap();
        assert!(started_rule);
        assert_eq!(
            backend_rule.added_fingerprints.lock().unwrap().as_slice(),
            &["fp-free-1080p"],
            "free_only rule set must reject non-free 4K and pick free 1080p"
        );
    }

    #[tokio::test]
    async fn locked_pipeline_gates_zero_snapshot_binds_valid_snapshot_and_handles_offline_snapshot_error()
     {
        struct FailingSnapshotPoller;

        #[async_trait]
        impl OfflinePoller for FailingSnapshotPoller {
            async fn check_cloud_offline(
                &self,
                _storage_id: &str,
                _task_id: &str,
                _remote_path: &str,
            ) -> Result<OfflineTaskStatus> {
                Ok(OfflineTaskStatus {
                    state: OfflineTaskState::Completed,
                    item_name: "Inception.2010.2160p.mkv".into(),
                    message: String::new(),
                })
            }

            async fn prepare_offline_snapshot(
                &self,
                _storage_id: &str,
                _task_id: &str,
                _item_name: &str,
                _locked_ctx: &LockedMediaContext,
            ) -> Result<i64> {
                Err(HexError::upstream("115 inbox scan failed"))
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                douban_id: String::new(),
                title: "盗梦空间".into(),
                original_title: "Inception".into(),
                year: 2010,
                status: "Released".into(),
                release_date: "2010-07-16".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "wanted".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();

        // 1. snapshot_id == 0 -> pipeline job MUST be inserted directly as needs_review + SNAPSHOT_MISSING
        let r_zero = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(0, 0)],
                    delivery_channel: "115_share".into(),
                    candidate_fingerprint: "fp-zero-snap".into(),
                    download_hash: "sw_zero".into(),
                    snapshot_id: 0,
                    create_pipeline_job_for_cloud: true,
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        let job_zero = store
            .get_media_pipeline_job(r_zero.pipeline_job_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job_zero.status, "needs_review");
        assert_eq!(job_zero.error_code, "SNAPSHOT_MISSING");

        // 2. snapshot_id > 0 -> pipeline job is `pending` AND immediately binds `share_transfer_snapshots.pipeline_job_id`
        let snap_id = store
            .create_share_transfer_snapshot(&hexgate_db::ShareTransferSnapshotRow {
                pipeline_job_id: 0,
                share_code: "sw_valid".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                top_level_json: r#"["Inception.2010"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let r_bound = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(0, 0)],
                    delivery_channel: "115_share".into(),
                    candidate_fingerprint: "fp-valid-snap".into(),
                    download_hash: "sw_valid".into(),
                    snapshot_id: snap_id,
                    create_pipeline_job_for_cloud: true,
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        let bound_job_id = r_bound.pipeline_job_id.unwrap();
        let job_bound = store
            .get_media_pipeline_job(bound_job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job_bound.status, "pending");
        let bound_snap = store
            .get_share_transfer_snapshot(snap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            bound_snap.pipeline_job_id, bound_job_id,
            "snapshot must be bound to pipeline_job_id immediately upon job creation"
        );

        // 3. Offline completion whose `prepare_offline_snapshot` returns Err MUST fail & blacklist attempt (not silently pass 0)
        let off_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-off-snap-err".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id]).unwrap(),
                delivery_method: "cloud_offline".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                offline_task_id: "off-hash-err".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut w_off = store.get_wanted_item(wanted[0].id).await.unwrap().unwrap();
        w_off.status = "grabbed".into();
        store.upsert_wanted_item(&w_off).await.unwrap();
        save_wanted_selection_state(
            &store,
            wanted[0].id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(off_att_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        let rep = orch
            .poll_cloud_offline_attempts(&FailingSnapshotPoller, now)
            .await
            .unwrap();
        assert_eq!(rep.completed, 0);
        assert_eq!(rep.timed_out_or_failed, 1);
        assert!(rep.pipeline_jobs_created.is_empty());
        let failed_att = store
            .get_subscription_attempt(off_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed_att.status, "failed");
        assert!(failed_att.blacklisted);
        let refreshed_wanted = store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(refreshed_wanted[0].status, "wanted");
    }

    #[test]
    fn dian115_lazy_unlock_routes_locked_cloud_share_magnet_and_ed2k_with_empty_download_url() {
        let order: Vec<String> = DEFAULT_DELIVERY_ORDER
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let caps_allow_paid = DeliveryCapabilities {
            storage_id: "115-main".into(),
            storage_provider: "115".into(),
            supports_share_transfer: true,
            supports_offline_download: true,
            supports_hexpool_rapid: true,
            has_downloader: true,
            allow_paid_lazy_unlock: true,
            paid_unlock_allowed_instances: None,
        };
        let caps_free_only = DeliveryCapabilities {
            allow_paid_lazy_unlock: false,
            ..caps_allow_paid.clone()
        };

        // 1. Free locked cloud_share with empty download_url (only external_id carries dian115:share:...)
        let free_share = CandidateInput {
            fingerprint: "fp-d115-share-free".into(),
            source_kind: "cloud_share".into(),
            external_id: "dian115:share:1001".into(),
            title: "Inception.2010.2160p.WEB-DL.mkv".into(),
            download_url: String::new(),
            requires_unlock: false,
            unlock_cost: 0,
            unlocked: false,
            ..Default::default()
        };
        let row_free_share = candidate_input_to_resource_row(&free_share);
        assert!(row_free_share.requires_unlock);
        assert_eq!(row_free_share.unlock_cost, 0);
        assert_eq!(row_free_share.provider, "115");
        let (r_free_share, rank_free_share) =
            route_candidate_input(&free_share, &order, &caps_free_only, "dian115");
        assert_eq!(
            r_free_share,
            DeliveryRoute::CloudShare {
                provider: "115".into()
            }
        );

        // 2. Paid locked cloud_share: blocked when allow_paid_lazy_unlock == false, deprioritized when true
        let paid_share = CandidateInput {
            fingerprint: "fp-d115-share-paid".into(),
            source_kind: "cloud_share".into(),
            provider: "dian115".into(),
            external_id: "dian115:share:1002".into(),
            title: "Inception.2010.2160p.REMUX.mkv".into(),
            download_url: String::new(),
            requires_unlock: true,
            unlock_cost: 50,
            unlocked: false,
            ..Default::default()
        };
        let (r_paid_blocked, _) =
            route_candidate_input(&paid_share, &order, &caps_free_only, "dian115");
        assert!(matches!(r_paid_blocked, DeliveryRoute::Blocked { .. }));
        let (r_paid_allowed, rank_paid_share) =
            route_candidate_input(&paid_share, &order, &caps_allow_paid, "dian115");
        assert_eq!(
            r_paid_allowed,
            DeliveryRoute::CloudShare {
                provider: "115".into()
            }
        );
        assert!(
            rank_paid_share > rank_free_share,
            "paid locked cloud_share must be deprioritized below free cloud_share"
        );

        // 2b. Already-unlocked on server (unlocked=true, requires_unlock=true, empty url) -> zero cost & allowed even in free_only mode
        let server_unlocked = CandidateInput {
            unlocked: true,
            ..paid_share.clone()
        };
        let row_su = candidate_input_to_resource_row(&server_unlocked);
        assert!(row_su.requires_unlock);
        assert_eq!(row_su.unlock_cost, 0);
        let (r_su, rank_su) =
            route_candidate_input(&server_unlocked, &order, &caps_free_only, "dian115");
        assert_eq!(
            r_su,
            DeliveryRoute::CloudShare {
                provider: "115".into()
            }
        );
        assert_eq!(rank_su, rank_free_share);

        // 3. Free & paid locked magnet with empty download_url -> routes to cloud_offline
        let free_mag = CandidateInput {
            fingerprint: "fp-d115-mag-free".into(),
            source_kind: "magnet".into(),
            provider: "dian115".into(),
            external_id: "dian115:share:2001".into(),
            title: "Inception.2010.2160p.WEB-DL.mkv".into(),
            download_url: String::new(),
            requires_unlock: true,
            unlock_cost: 0,
            unlocked: false,
            ..Default::default()
        };
        let (r_free_mag, rank_free_mag) =
            route_candidate_input(&free_mag, &order, &caps_free_only, "dian115");
        assert_eq!(
            r_free_mag,
            DeliveryRoute::CloudOffline {
                offline_url: "dian115:share:2001".into()
            }
        );

        let paid_mag = CandidateInput {
            unlock_cost: 30,
            ..free_mag.clone()
        };
        assert!(matches!(
            route_candidate_input(&paid_mag, &order, &caps_free_only, "dian115").0,
            DeliveryRoute::Blocked { .. }
        ));
        let (r_paid_mag, rank_paid_mag) =
            route_candidate_input(&paid_mag, &order, &caps_allow_paid, "dian115");
        assert_eq!(
            r_paid_mag,
            DeliveryRoute::CloudOffline {
                offline_url: "dian115:share:2001".into()
            }
        );
        assert!(rank_paid_mag > rank_free_mag);

        // 4. Free & paid locked ed2k with empty download_url -> routes to cloud_offline
        let free_ed2k = CandidateInput {
            fingerprint: "fp-d115-ed2k-free".into(),
            source_kind: "ed2k".into(),
            provider: "dian115".into(),
            external_id: "dian115:share:3001".into(),
            title: "Inception.2010.1080p.BluRay.mkv".into(),
            download_url: String::new(),
            requires_unlock: true,
            unlock_cost: 0,
            unlocked: false,
            ..Default::default()
        };
        let (r_free_ed2k, rank_free_ed2k) =
            route_candidate_input(&free_ed2k, &order, &caps_free_only, "dian115");
        assert_eq!(
            r_free_ed2k,
            DeliveryRoute::CloudOffline {
                offline_url: "dian115:share:3001".into()
            }
        );

        let paid_ed2k = CandidateInput {
            unlock_cost: 20,
            ..free_ed2k.clone()
        };
        assert!(matches!(
            route_candidate_input(&paid_ed2k, &order, &caps_free_only, "dian115").0,
            DeliveryRoute::Blocked { .. }
        ));
        let (r_paid_ed2k, rank_paid_ed2k) =
            route_candidate_input(&paid_ed2k, &order, &caps_allow_paid, "dian115");
        assert_eq!(
            r_paid_ed2k,
            DeliveryRoute::CloudOffline {
                offline_url: "dian115:share:3001".into()
            }
        );
        assert!(rank_paid_ed2k > rank_free_ed2k);
    }

    #[tokio::test]
    async fn parallel_trial_replacement_computes_selective_pt_files_and_persists_selected_files_json()
     {
        struct SelectiveTrialPtBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            trial_files: Vec<PtTorrentFile>,
            captured_selected: Mutex<Vec<Vec<i64>>>,
        }

        #[async_trait]
        impl PtDeliveryBackend for SelectiveTrialPtBackend {
            async fn get_torrent(
                &self,
                _downloader_id: &str,
                info_hash: &str,
                _include_files: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }
            async fn inspect_trial_torrent_files(
                &self,
                _downloader_id: &str,
                _candidate: &ResourceCandidateRow,
            ) -> Result<Vec<PtTorrentFile>> {
                Ok(self.trial_files.clone())
            }
            async fn add_trial_torrent(
                &self,
                _downloader_id: &str,
                _candidate: &ResourceCandidateRow,
                selected_files: &[i64],
                _total_files: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.captured_selected
                    .lock()
                    .unwrap()
                    .push(selected_files.to_vec());
                Ok(TrialTorrentSubmitResult {
                    info_hash: "trial_selective_hash".into(),
                    already_exists: false,
                })
            }
            async fn delete_tasks(
                &self,
                _downloader_id: &str,
                _hashes: &[String],
                _delete_files: bool,
            ) -> Result<()> {
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _downloader_id: &str,
                save_path: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: save_path.to_owned(),
                    reason: String::new(),
                })
            }
            async fn stage_and_upload(
                &self,
                req: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                    snapshot_id: 99,
                    staged_file_count: 1,
                    used_hardlink: true,
                })
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 120,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "人生切割术".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_media_seasons(
                media_id,
                &[MediaSeasonRow {
                    media_item_id: media_id,
                    season_number: 1,
                    name: "Season 1".into(),
                    episode_count: 4,
                    air_date: "2022-02-18".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        for ep in [2_i64, 4_i64] {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "tv".into(),
                    season_number: 1,
                    episode_number: ep,
                    in_scope: true,
                    air_date: "2022-02-18".into(),
                    status: "grabbed".into(),
                    search_attempts: 0,
                    current_file_path: String::new(),
                    current_storage_id: String::new(),
                    active_info_hash: "stalled_old_hash".into(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let wanted_ids: Vec<i64> = store
            .list_wanted_items(sub_id)
            .await
            .unwrap()
            .into_iter()
            .map(|w| w.id)
            .collect();

        // Seed alternative season-pack PT candidate
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-alt-pack".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Severance.S01.Complete.2160p.WEB-DL.H265.中字-AltGrp".into(),
                download_url: "https://pt.example.org/download.php?id=99&passkey=abc".into(),
                info_hash: "trial_selective_hash".into(),
                tmdb_id: 95396,
                size_bytes: 12_000_000_000,
                seeders: Some(25),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let _old_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-old-stalled".into(),
                units_json: serde_json::to_string(&wanted_ids).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "stalled_old_hash".into(),
                status: "active".into(),
                stalled_since: Some((now - ChronoDuration::minutes(30)).to_rfc3339()),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut torrents = HashMap::new();
        torrents.insert(
            "stalled_old_hash".into(),
            PtTorrentStatus {
                info_hash: "stalled_old_hash".into(),
                state: "stalledDL".into(),
                progress: 0.01,
                downloaded_bytes: 0,
                download_speed: 0,
                save_path: "/downloads/sev".into(),
                ..Default::default()
            },
        );
        let backend = SelectiveTrialPtBackend {
            torrents: Mutex::new(torrents),
            trial_files: vec![
                PtTorrentFile {
                    index: 0,
                    name: "Severance.S01/Severance.S01E01.2160p.mkv".into(),
                    size: 3_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 1,
                    name: "Severance.S01/Severance.S01E02.2160p.mkv".into(),
                    size: 3_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 2,
                    name: "Severance.S01/Severance.S01E03.2160p.mkv".into(),
                    size: 3_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 3,
                    name: "Severance.S01/Severance.S01E04.2160p.mkv".into(),
                    size: 3_000_000_000,
                    ..Default::default()
                },
            ],
            captured_selected: Mutex::new(Vec::new()),
        };

        let rep = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep.trial_started, 1);

        let captured = backend.captured_selected.lock().unwrap().clone();
        assert_eq!(
            captured,
            vec![vec![1, 3]],
            "start_parallel_trial_replacement must pass only wanted episode indices [1, 3]"
        );

        let attempts = store.list_subscription_attempts(sub_id, 20).await.unwrap();
        let trial_att = attempts
            .iter()
            .find(|a| a.info_hash == "trial_selective_hash")
            .expect("trial attempt must be persisted");
        assert_eq!(trial_att.selected_files_json, "[1,3]");
    }

    #[test]
    fn locked_dian115_reference_recognizes_legacy_dian115_res_and_resource_tokens() {
        assert!(is_locked_dian115_reference("dian115-res:500"));
        assert!(is_locked_dian115_reference("DIAN115-RES:500"));
        assert!(is_locked_dian115_reference("resource:500"));
        assert!(is_locked_dian115_reference("dian115:100:500"));
        assert!(is_locked_dian115_reference("share:100"));
        assert!(!is_locked_dian115_reference("https://115cdn.com/s/sw123"));
        assert!(!is_locked_dian115_reference(""));

        let caps = DeliveryCapabilities {
            storage_provider: "115".into(),
            supports_share_transfer: true,
            allow_paid_lazy_unlock: true,
            ..Default::default()
        };
        let order = effective_delivery_order(&[], &[]);
        for ext_id in ["dian115-res:500", "resource:500"] {
            let cand = CandidateInput {
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                external_id: ext_id.into(),
                title: "Severance Complete".into(),
                requires_unlock: true,
                unlock_cost: 0,
                ..Default::default()
            };
            let (route, _) = route_candidate_input(&cand, &order, &caps, "dian115");
            assert_eq!(
                route,
                DeliveryRoute::CloudShare {
                    provider: "115".into(),
                },
                "expected CloudShare route for locked external_id={ext_id}"
            );
        }
    }

    #[tokio::test]
    async fn record_delivery_dispatch_binds_episode_claims_for_try_claim_and_batch_release() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();
        let expires_at = (now + ChronoDuration::hours(24)).to_rfc3339();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[2]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        for ep in 1..=4 {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "tv".into(),
                    season_number: 2,
                    episode_number: ep,
                    in_scope: true,
                    air_date: "2025-01-17".into(),
                    status: "wanted".into(),
                    search_attempts: 0,
                    current_file_path: String::new(),
                    current_storage_id: String::new(),
                    active_info_hash: String::new(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let wid = |ep: i64| wanted.iter().find(|w| w.episode_number == ep).unwrap().id;

        // 1. Ep1 claimed via `try_claim_episode` (`tmdb:<id>:s2`, wanted_item_id = NULL, attempt_id = NULL)
        assert!(
            store
                .try_claim_episode(
                    "tmdb:95396:s2",
                    1,
                    sub_id,
                    "fp-e1-initial",
                    "pt",
                    "subscription_engine",
                    Some(&expires_at),
                )
                .await
                .unwrap()
        );

        // 2. Ep2 & Ep3 claimed via `acquire_episode_claims_batch` (`sub:<id>:s2`, attempt_id = None)
        let (batch_acquired, conflicts) = store
            .acquire_episode_claims_batch(
                &[
                    DownloadEpisodeClaimInput {
                        scope_key: format!("sub:{sub_id}:s2"),
                        episode: 2,
                        subscription_id: sub_id,
                        wanted_item_id: Some(wid(2)),
                        attempt_id: None,
                        task_id: String::new(),
                        source_type: "pt_upload".into(),
                        owner: "batch-test".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                    DownloadEpisodeClaimInput {
                        scope_key: format!("sub:{sub_id}:s2"),
                        episode: 3,
                        subscription_id: sub_id,
                        wanted_item_id: Some(wid(3)),
                        attempt_id: None,
                        task_id: String::new(),
                        source_type: "pt_upload".into(),
                        owner: "batch-test".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                ],
                true,
            )
            .await
            .unwrap();
        assert_eq!(batch_acquired.len(), 2);
        assert!(conflicts.is_empty());

        // 3. Unrelated Ep4 claim must NOT be touched when Ep1 or Ep2/Ep3 attempts are released
        assert!(
            store
                .try_claim_episode(
                    "tmdb:95396:s2",
                    4,
                    sub_id,
                    "fp-e4-other",
                    "cloud_offline",
                    "subscription_engine",
                    Some(&expires_at),
                )
                .await
                .unwrap()
        );

        // Dispatch Ep1 via `units` -> binds `try_claim_episode` row to `att1`
        let r1 = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(2, 1)],
                    delivery_channel: "115_offline".into(),
                    candidate_fingerprint: "fp-e1-initial".into(),
                    offline_task_id: "off-hash-e1".into(),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();

        // Dispatch Ep2+Ep3 via `wanted_ids` -> binds batch claim rows to `att2`
        let r2 = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    wanted_ids: vec![wid(2), wid(3)],
                    delivery_channel: "downloader:qb-1".into(),
                    candidate_fingerprint: "fp-pack-e2e3".into(),
                    download_hash: "aabbccddeeff00112233445566778899aabbccdd".into(),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();

        // Releasing att1 must delete Ep1's `try_claim_episode` claim (rows_affected == 1)
        let rel1 = store
            .release_episode_claims_by_attempt(r1.attempt_id)
            .await
            .unwrap();
        assert_eq!(
            rel1, 1,
            "release_episode_claims_by_attempt must delete try_claim_episode row bound by record_delivery_dispatch"
        );
        let remaining_after_1 = store
            .list_active_episode_claims(Some(sub_id), 20)
            .await
            .unwrap();
        assert_eq!(remaining_after_1.len(), 3);
        assert!(remaining_after_1.iter().all(|c| c.episode != 1));

        // Releasing att2 must delete both Ep2 & Ep3 batch claims (rows_affected == 2), leaving only Ep4
        let rel2 = store
            .release_episode_claims_by_attempt(r2.attempt_id)
            .await
            .unwrap();
        assert_eq!(
            rel2, 2,
            "release_episode_claims_by_attempt must delete batch claim rows bound by record_delivery_dispatch"
        );
        let remaining_after_2 = store
            .list_active_episode_claims(Some(sub_id), 20)
            .await
            .unwrap();
        assert_eq!(remaining_after_2.len(), 1);
        assert_eq!(remaining_after_2[0].episode, 4);

        // Re-claiming Ep1 after failure release must now succeed immediately (no stale lock!)
        assert!(
            store
                .try_claim_episode(
                    "tmdb:95396:s2",
                    1,
                    sub_id,
                    "fp-e1-retry",
                    "pt",
                    "subscription_engine",
                    Some(&expires_at),
                )
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn wave22_a3_wash_enqueue_err_warns_and_fulfills_without_rollback_loop() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 1396,
                imdb_id: "tt0903747".into(),
                douban_id: String::new(),
                title: "Breaking Bad".into(),
                original_title: "Breaking Bad".into(),
                year: 2008,
                status: "Ended".into(),
                release_date: "2008-01-20".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2008-01-20".into(),
                status: "organizing".into(),
                search_attempts: 2,
                current_file_path: "/tv/Breaking Bad/S01/Breaking.Bad.S01E01.1080p.mkv".into(),
                current_storage_id: "115".into(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let w_id = wanted[0].id;

        // Hold an active episode claim for this wanted item to verify it is released on fulfill
        let expires_at = (now + ChronoDuration::hours(2)).to_rfc3339();
        let (claims, conflicts) = store
            .acquire_episode_claims_batch(
                &[hexgate_db::DownloadEpisodeClaimInput {
                    scope_key: "tmdb:1396:s1".into(),
                    episode: 1,
                    subscription_id: sub_id,
                    wanted_item_id: Some(w_id),
                    attempt_id: Some(77),
                    task_id: "wash-task".into(),
                    source_type: "cloud_offline".into(),
                    owner: "orchestrator".into(),
                    expires_at: Some(expires_at),
                }],
                true,
            )
            .await
            .unwrap();
        assert_eq!(claims.len(), 1);
        assert!(conflicts.is_empty());

        let old_q = QualitySnapshot {
            version: 1,
            resolution: "1080p".into(),
            source_tier: "web-dl".into(),
            ..Default::default()
        };
        let new_q = QualitySnapshot {
            version: 1,
            resolution: "2160p".into(),
            source_tier: "remux".into(),
            ..Default::default()
        };
        save_wanted_selection_state(
            &store,
            w_id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115".into(),
                upgrade_from_file_path: "/tv/Breaking Bad/S01/Breaking.Bad.S01E01.1080p.mkv".into(),
                upgrade_from_quality: Some(old_q),
                upgrade_target_quality: Some(new_q.clone()),
                pipeline_job_id: Some(909),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let new_path = "/tv/Breaking Bad/S01/Breaking.Bad.S01E01.2160p.REMUX.mkv".to_string();
        let mut insps = HashMap::new();
        insps.insert(
            909,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![(1, 1, new_path.clone())],
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        let failing_wash = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: true,
            enqueued: Mutex::new(Vec::new()),
        };

        let rep = orch
            .poll_organizing_wanted(&failing_wash, now)
            .await
            .unwrap();
        assert_eq!(rep.checked, 1);
        assert_eq!(rep.fulfilled, 1);
        assert_eq!(rep.wash_reverted, 0);
        assert_eq!(rep.wash_deletions_enqueued, 0);
        assert_eq!(rep.warnings.len(), 1);
        assert!(rep.warnings[0].contains("Breaking.Bad.S01E01.1080p.mkv"));

        let w_after = store.get_wanted_item(w_id).await.unwrap().unwrap();
        assert_eq!(w_after.status, "fulfilled");
        assert_eq!(w_after.current_file_path, new_path);

        let sel_after = load_wanted_selection_state(&store, w_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel_after.phase, "ready");
        assert!(!sel_after.upgrade_pending);
        assert_eq!(sel_after.pending_deletion_id, 0);
        assert_eq!(sel_after.current_quality, Some(new_q));

        // Claim released
        assert!(
            store
                .list_active_episode_claims(Some(sub_id), 20)
                .await
                .unwrap()
                .is_empty()
        );

        // Activity log recorded both wash_cleanup_warn and upgrade_completed
        let (acts, _) = store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        assert!(acts.iter().any(|a| a.event_type == "wash_cleanup_warn"));
        assert!(acts.iter().any(|a| a.event_type == "upgrade_completed"));

        // Polling again is a no-op (no rollback / wash loop)
        let rep2 = orch
            .poll_organizing_wanted(&failing_wash, now)
            .await
            .unwrap();
        assert_eq!(rep2.checked, 0);
        assert_eq!(rep2.wash_reverted, 0);
    }

    #[tokio::test]
    async fn wave22_a3_parallel_trial_replacement_respects_source_ids_whitelist() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 60,
            trial_min_bytes_growth: 1024,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 438631,
                imdb_id: "tt1160419".into(),
                douban_id: String::new(),
                title: "沙丘".into(),
                original_title: "Dune".into(),
                year: 2021,
                status: "Released".into(),
                release_date: "2021-10-22".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                // Strict whitelist: only pt-allowed is permitted!
                source_ids_json: r#"["pt-allowed"]"#.into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2021-10-22".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: "stalled_old_hash".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();

        let old_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-stalled-old".into(),
                source_instance_id: "pt-allowed".into(),
                source_kind: "torrent".into(),
                provider: "pt-allowed".into(),
                title: "Dune.2021.1080p.WEB-DL.HEVC.CHS-OldGrp".into(),
                download_url: "https://pt.allowed/download.php?id=1".into(),
                info_hash: "stalled_old_hash".into(),
                tmdb_id: 438631,
                hit_and_run: Some(false),
                seeders: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();

        // Candidate from a non-whitelisted source with higher resolution (would win if unfiltered!)
        let _forbidden_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-forbidden-4k".into(),
                source_instance_id: "pt-forbidden".into(),
                source_kind: "torrent".into(),
                provider: "pt-forbidden".into(),
                title: "Dune.2021.2160p.REMUX.HEVC.CHS-ForbiddenGrp".into(),
                download_url: "https://pt.forbidden/download.php?id=99".into(),
                info_hash: "forbidden_4k_hash".into(),
                tmdb_id: 438631,
                hit_and_run: Some(false),
                seeders: Some(200),
                ..Default::default()
            })
            .await
            .unwrap();

        let old_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_id: Some(old_cand.id),
                candidate_fingerprint: "fp-stalled-old".into(),
                units_json: serde_json::to_string(&vec![wanted[0].id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "stalled_old_hash".into(),
                save_path: "/downloads/dune".into(),
                status: "active".into(),
                stalled_since: Some((now - ChronoDuration::minutes(30)).to_rfc3339()),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut tmap = HashMap::new();
        tmap.insert(
            "stalled_old_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "stalled_old_hash".into(),
                state: "stalledDL".into(),
                progress: 0.0,
                downloaded_bytes: 0,
                download_speed: 0,
                save_path: "/downloads/dune".into(),
                ..Default::default()
            },
        );
        let backend = MockPtBackend {
            torrents: Mutex::new(tmap),
            deleted: Mutex::new(Vec::new()),
            landing_ok: true,
        };

        // Only forbidden source exists -> must NOT start trial!
        let r1 = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(r1.trial_started, 0);
        assert_eq!(
            store
                .get_subscription_attempt(old_att_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );

        // Now add a lower-res candidate from the whitelisted source -> trial MUST pick it, not forbidden 4K!
        let _allowed_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-allowed-1080p".into(),
                source_instance_id: "pt-allowed".into(),
                source_kind: "torrent".into(),
                provider: "pt-allowed".into(),
                title: "Dune.2021.1080p.WEB-DL.HEVC.CHS-AllowedGrp".into(),
                download_url: "https://pt.allowed/download.php?id=2".into(),
                info_hash: "allowed_1080p_hash".into(),
                tmdb_id: 438631,
                hit_and_run: Some(false),
                seeders: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();

        let r2 = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(r2.trial_started, 1);
        let attempts = store.list_subscription_attempts(sub_id, 10).await.unwrap();
        let trial_att = attempts
            .iter()
            .find(|a| a.status == "trial")
            .expect("trial attempt must be created from allowed source");
        assert_eq!(trial_att.candidate_fingerprint, "fp-allowed-1080p");
    }

    #[tokio::test]
    async fn wave22_a3_promote_trial_attempt_atomically_rebinds_episode_claims() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 60,
            trial_min_bytes_growth: 1024,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[2]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 2,
                episode_number: 1,
                in_scope: true,
                air_date: "2025-01-17".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: "old_pt_hash".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let w_id = wanted[0].id;

        let old_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-old-ep1".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "old_pt_hash".into(),
                save_path: "/downloads/sev".into(),
                status: "replacement_pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let trial_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-trial-ep1".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "trial_pt_hash".into(),
                save_path: "/downloads/sev-trial".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(old_att_id),
                ..Default::default()
            })
            .await
            .unwrap();

        // Bind episode claim to old_att_id before promotion
        let expires_at = (now + ChronoDuration::hours(2)).to_rfc3339();
        let (claims, conflicts) = store
            .acquire_episode_claims_batch(
                &[hexgate_db::DownloadEpisodeClaimInput {
                    scope_key: "tmdb:95396:s2".into(),
                    episode: 1,
                    subscription_id: sub_id,
                    wanted_item_id: Some(w_id),
                    attempt_id: Some(old_att_id),
                    task_id: "old_pt_hash".into(),
                    source_type: "pt".into(),
                    owner: "orchestrator".into(),
                    expires_at: Some(expires_at.clone()),
                }],
                true,
            )
            .await
            .unwrap();
        assert_eq!(claims.len(), 1);
        assert!(conflicts.is_empty());

        let mut tmap = HashMap::new();
        tmap.insert(
            "old_pt_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "old_pt_hash".into(),
                state: "stalledDL".into(),
                progress: 0.0,
                downloaded_bytes: 0,
                download_speed: 0,
                save_path: "/downloads/sev".into(),
                ..Default::default()
            },
        );
        tmap.insert(
            "trial_pt_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "trial_pt_hash".into(),
                state: "downloading".into(),
                progress: 0.30,
                downloaded_bytes: 4_000_000,
                download_speed: 500_000,
                save_path: "/downloads/sev-trial".into(),
                ..Default::default()
            },
        );
        let backend = MockPtBackend {
            torrents: Mutex::new(tmap),
            deleted: Mutex::new(Vec::new()),
            landing_ok: true,
        };

        let rep = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep.trial_promoted, 1);

        // Claim MUST still exist immediately after promotion (zero lock vacuum) and belong to trial_att
        let active_claims = store
            .list_active_episode_claims(Some(sub_id), 20)
            .await
            .unwrap();
        assert_eq!(active_claims.len(), 1);
        assert_eq!(active_claims[0].episode, 1);
        assert_eq!(active_claims[0].task_id, "trial_pt_hash");

        // Concurrent acquisition for S02E01 MUST still be blocked while trial_att is active
        assert!(
            !store
                .try_claim_episode(
                    "tmdb:95396:s2",
                    1,
                    sub_id,
                    "fp-other-dup",
                    "cloud_offline",
                    "subscription_engine",
                    Some(&expires_at),
                )
                .await
                .unwrap()
        );

        // Releasing old_att_id does NOT touch the rebound claim
        assert_eq!(
            store
                .release_episode_claims_by_attempt(old_att_id)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .list_active_episode_claims(Some(sub_id), 20)
                .await
                .unwrap()
                .len(),
            1
        );

        // When trial_att finishes/fails, release by trial_att_id cleanly releases the claim
        assert_eq!(
            store
                .release_episode_claims_by_attempt(trial_att_id)
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .list_active_episode_claims(Some(sub_id), 20)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn wave23_a2_poll_pt_attempts_skips_cancelled_sibling_trial_without_blacklisting() {
        struct LiveDeletePtBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            deleted: Mutex<Vec<String>>,
            remove_on_delete: bool,
        }

        #[async_trait]
        impl PtDeliveryBackend for LiveDeletePtBackend {
            async fn get_torrent(
                &self,
                _downloader_id: &str,
                info_hash: &str,
                _include_files: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }

            async fn add_trial_torrent(
                &self,
                _downloader_id: &str,
                _candidate: &ResourceCandidateRow,
                _selected_files: &[i64],
                _total_files: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                Ok(TrialTorrentSubmitResult::default())
            }

            async fn delete_tasks(
                &self,
                _downloader_id: &str,
                hashes: &[String],
                _delete_files: bool,
            ) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                if self.remove_on_delete {
                    let mut map = self.torrents.lock().unwrap();
                    for h in hashes {
                        map.remove(h);
                    }
                }
                Ok(())
            }

            async fn check_local_landing_dir(
                &self,
                _downloader_id: &str,
                save_path: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: save_path.to_owned(),
                    reason: String::new(),
                })
            }

            async fn stage_and_upload(
                &self,
                req: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                    snapshot_id: 77,
                    staged_file_count: req.files.len().max(1),
                    used_hardlink: true,
                })
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            trial_min_bytes_growth: 1024,
            seed_guard: hexgate_core::SubscriptionSeedGuard {
                auto_delete_after_satisfied: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                douban_id: String::new(),
                title: "盗梦空间".into(),
                original_title: "Inception".into(),
                year: 2010,
                status: "Released".into(),
                release_date: "2010-07-16".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115".into(),
                active_info_hash: "orig_fast_hash".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let w_id = wanted[0].id;

        // Original attempt (earlier in poll snapshot) + sibling trial attempt (later in same poll snapshot)
        let orig_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-orig-fast".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "orig_fast_hash".into(),
                save_path: "/downloads/inception".into(),
                status: "replacement_pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let trial_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-sibling-trial".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "sibling_trial_hash".into(),
                save_path: "/downloads/inception-trial".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(orig_att_id),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut torrents = HashMap::new();
        torrents.insert(
            "orig_fast_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "orig_fast_hash".into(),
                state: "seeding".into(),
                progress: 1.0,
                downloaded_bytes: 15_000_000_000,
                download_speed: 0,
                save_path: "/downloads/inception".into(),
                root_name: "Inception.2010".into(),
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "Inception.2010.2160p.mkv".into(),
                    size: 15_000_000_000,
                    selected: true,
                    progress: 1.0,
                }],
                ..Default::default()
            },
        );
        torrents.insert(
            "sibling_trial_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "sibling_trial_hash".into(),
                state: "downloading".into(),
                progress: 0.0,
                downloaded_bytes: 0,
                download_speed: 0,
                save_path: "/downloads/inception-trial".into(),
                ..Default::default()
            },
        );

        // Live downloader removes `sibling_trial_hash` immediately upon `delete_tasks`.
        // Without the stale-snapshot guard, the second loop iteration would see `get_torrent == None`
        // and overwrite the cancelled trial to `failed + blacklisted = true`.
        let backend = LiveDeletePtBackend {
            torrents: Mutex::new(torrents),
            deleted: Mutex::new(Vec::new()),
            remove_on_delete: true,
        };

        let rep = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep.staged_uploaded, 1);
        assert_eq!(rep.trial_failed, 0);
        assert_eq!(rep.trial_promoted, 0);
        assert_eq!(
            backend.deleted.lock().unwrap().as_slice(),
            &["sibling_trial_hash"]
        );

        let orig_after = store
            .get_subscription_attempt(orig_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(orig_after.status, "cleanup_pending");
        assert!(!orig_after.blacklisted);
        assert!(orig_after.pipeline_job_id.is_some());

        let trial_after = store
            .get_subscription_attempt(trial_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(trial_after.status, "cancelled");
        assert!(
            !trial_after.blacklisted,
            "sibling trial cancelled by original completion must NEVER be blacklisted"
        );
        assert!(
            store
                .list_blacklisted_fingerprints(sub_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn wave23_a2_promote_trial_attempt_guards_cancelled_trial_and_cleanup_pending_original() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            trial_min_bytes_growth: 1024,
            seed_guard: hexgate_core::SubscriptionSeedGuard {
                auto_delete_after_satisfied: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 157336,
                imdb_id: "tt0816692".into(),
                douban_id: String::new(),
                title: "星际穿越".into(),
                original_title: "Interstellar".into(),
                year: 2014,
                status: "Released".into(),
                release_date: "2014-11-05".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2014-11-05".into(),
                status: "organizing".into(),
                search_attempts: 1,
                current_file_path: "/Inbox/pt-orig".into(),
                current_storage_id: "115".into(),
                active_info_hash: "orig_cleanup_hash".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let w_id = wanted[0].id;

        let orig_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-orig-cleanup".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "orig_cleanup_hash".into(),
                save_path: "/downloads/interstellar".into(),
                pipeline_job_id: Some(888),
                status: "cleanup_pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        save_wanted_selection_state(
            &store,
            w_id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(orig_att_id),
                pipeline_job_id: Some(888),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // Case 1: Trial already cancelled in DB, downloader delete delayed -> stale in-memory
        // `status = "trial"` passed to `promote_trial_attempt` must be rejected without
        // resurrecting trial or mutating `cleanup_pending` original / `organizing` wanted.
        let cancelled_trial_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-cancelled-trial".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "delayed_delete_trial_hash".into(),
                save_path: "/downloads/interstellar-trial".into(),
                status: "cancelled".into(),
                replaced_attempt_id: Some(orig_att_id),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut stale_trial = store
            .get_subscription_attempt(cancelled_trial_id)
            .await
            .unwrap()
            .unwrap();
        stale_trial.status = "trial".into(); // stale snapshot before cancellation

        let delayed_trial_task = PtTorrentStatus {
            info_hash: "delayed_delete_trial_hash".into(),
            state: "seeding".into(),
            progress: 1.0,
            downloaded_bytes: 12_000_000_000,
            download_speed: 0,
            save_path: "/downloads/interstellar-trial".into(),
            ..Default::default()
        };
        let mut tmap = HashMap::new();
        tmap.insert(
            "delayed_delete_trial_hash".to_owned(),
            delayed_trial_task.clone(),
        );
        tmap.insert(
            "orig_cleanup_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "orig_cleanup_hash".into(),
                state: "seeding".into(),
                progress: 1.0,
                downloaded_bytes: 12_000_000_000,
                seeding_time_sec: 600,
                ratio: 0.2,
                save_path: "/downloads/interstellar".into(),
                ..Default::default()
            },
        );
        let backend = MockPtBackend {
            torrents: Mutex::new(tmap),
            deleted: Mutex::new(Vec::new()),
            landing_ok: true,
        };

        let promoted = orch
            .promote_trial_attempt(&mut stale_trial, &delayed_trial_task, &backend)
            .await
            .unwrap();
        assert!(!promoted, "already-cancelled trial must never be promoted");
        let cancelled_after = store
            .get_subscription_attempt(cancelled_trial_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancelled_after.status, "cancelled");
        assert!(!cancelled_after.blacklisted);
        let orig_after = store
            .get_subscription_attempt(orig_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(orig_after.status, "cleanup_pending");
        assert!(!orig_after.blacklisted);
        let w_after = store.get_wanted_item(w_id).await.unwrap().unwrap();
        assert_eq!(w_after.status, "organizing");
        assert_eq!(w_after.active_info_hash, "orig_cleanup_hash");
        assert!(backend.deleted.lock().unwrap().is_empty());

        // Case 2: Trial still marked `"trial"` in DB while original already progressed to
        // `cleanup_pending` -> `poll_pt_attempts` must abort promotion, cancel the trial
        // (`blacklisted = false`), clean it from downloader, and keep `cleanup_pending` intact.
        let racing_trial_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-racing-trial".into(),
                units_json: serde_json::to_string(&vec![w_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "racing_trial_hash".into(),
                save_path: "/downloads/interstellar-trial-2".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(orig_att_id),
                ..Default::default()
            })
            .await
            .unwrap();
        backend.torrents.lock().unwrap().insert(
            "racing_trial_hash".to_owned(),
            PtTorrentStatus {
                info_hash: "racing_trial_hash".into(),
                state: "seeding".into(),
                progress: 1.0,
                downloaded_bytes: 12_000_000_000,
                download_speed: 0,
                save_path: "/downloads/interstellar-trial-2".into(),
                ..Default::default()
            },
        );

        let rep = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep.trial_promoted, 0);
        assert_eq!(rep.staged_uploaded, 0);
        assert_eq!(
            backend.deleted.lock().unwrap().as_slice(),
            &["racing_trial_hash"]
        );

        let racing_after = store
            .get_subscription_attempt(racing_trial_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(racing_after.status, "cancelled");
        assert!(!racing_after.blacklisted);

        let orig_after_2 = store
            .get_subscription_attempt(orig_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(orig_after_2.status, "cleanup_pending");
        assert!(!orig_after_2.blacklisted);
        let w_after_2 = store.get_wanted_item(w_id).await.unwrap().unwrap();
        assert_eq!(w_after_2.status, "organizing");
        assert_eq!(w_after_2.active_info_hash, "orig_cleanup_hash");
        let sel_after_2 = load_wanted_selection_state(&store, w_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel_after_2.active_attempt_id, Some(orig_att_id));
    }

    #[tokio::test]
    async fn wave23_a2_poll_organizing_season_pack_partial_missing_preserves_cleanup_pending_attempt()
     {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "人生切割术".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        for ep in 1..=2 {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "episode".into(),
                    season_number: 1,
                    episode_number: ep,
                    in_scope: true,
                    air_date: format!("2022-02-{:02}", 17 + ep),
                    status: "organizing".into(),
                    search_attempts: 1,
                    current_file_path: "/Inbox/pack-s01".into(),
                    current_storage_id: "115".into(),
                    active_info_hash: "pack_seed_hash".into(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let w1_id = wanted.iter().find(|w| w.episode_number == 1).unwrap().id;
        let w2_id = wanted.iter().find(|w| w.episode_number == 2).unwrap().id;

        let pack_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-pack-s01".into(),
                units_json: serde_json::to_string(&vec![w1_id, w2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "pack_seed_hash".into(),
                save_path: "/downloads/sev-s01".into(),
                pipeline_job_id: Some(701),
                status: "cleanup_pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        for wid in [w1_id, w2_id] {
            save_wanted_selection_state(
                &store,
                wid,
                Some(&WantedSelectionState {
                    active_attempt_id: Some(pack_att_id),
                    pipeline_job_id: Some(701),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        }

        // Hold claims for Ep1, Ep2, and an extra Ep3 on the same attempt to verify Ep2 rollback
        // only releases Ep2's claim and NEVER wipes sibling claims on the shared attempt.
        let expires_at = (now + ChronoDuration::hours(2)).to_rfc3339();
        let (claims, conflicts) = store
            .acquire_episode_claims_batch(
                &[
                    hexgate_db::DownloadEpisodeClaimInput {
                        scope_key: "tmdb:95396:s1".into(),
                        episode: 1,
                        subscription_id: sub_id,
                        wanted_item_id: Some(w1_id),
                        attempt_id: Some(pack_att_id),
                        task_id: "pack_seed_hash".into(),
                        source_type: "pt".into(),
                        owner: "orchestrator".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                    hexgate_db::DownloadEpisodeClaimInput {
                        scope_key: "tmdb:95396:s1".into(),
                        episode: 2,
                        subscription_id: sub_id,
                        wanted_item_id: Some(w2_id),
                        attempt_id: Some(pack_att_id),
                        task_id: "pack_seed_hash".into(),
                        source_type: "pt".into(),
                        owner: "orchestrator".into(),
                        expires_at: Some(expires_at.clone()),
                    },
                    hexgate_db::DownloadEpisodeClaimInput {
                        scope_key: "tmdb:95396:s1".into(),
                        episode: 3,
                        subscription_id: sub_id,
                        wanted_item_id: None,
                        attempt_id: Some(pack_att_id),
                        task_id: "pack_seed_hash".into(),
                        source_type: "pt".into(),
                        owner: "orchestrator".into(),
                        expires_at: Some(expires_at),
                    },
                ],
                true,
            )
            .await
            .unwrap();
        assert_eq!(claims.len(), 3);
        assert!(conflicts.is_empty());

        let mut insps = HashMap::new();
        insps.insert(
            701,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![(
                    1,
                    1,
                    "/tv/Severance/Season 1/Severance.S01E01.2160p.mkv".into(),
                )],
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        let wash_backend = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: false,
            enqueued: Mutex::new(Vec::new()),
        };

        let rep = orch
            .poll_organizing_wanted(&wash_backend, now)
            .await
            .unwrap();
        assert_eq!(rep.checked, 2);
        assert_eq!(rep.fulfilled, 1);
        assert_eq!(rep.normal_reverted, 1);
        assert_eq!(rep.warnings.len(), 1);
        assert!(rep.warnings[0].contains("S01E02"));

        let w1_after = store.get_wanted_item(w1_id).await.unwrap().unwrap();
        assert_eq!(w1_after.status, "fulfilled");
        assert_eq!(
            w1_after.current_file_path,
            "/tv/Severance/Season 1/Severance.S01E01.2160p.mkv"
        );

        let w2_after = store.get_wanted_item(w2_id).await.unwrap().unwrap();
        assert_eq!(w2_after.status, "wanted");
        assert!(w2_after.current_file_path.is_empty());
        assert!(w2_after.active_info_hash.is_empty());
        assert!(
            load_wanted_selection_state(&store, w2_id)
                .await
                .unwrap()
                .is_none()
        );

        // Shared attempt MUST stay `cleanup_pending` and NOT blacklisted!
        let att_after = store
            .get_subscription_attempt(pack_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(att_after.status, "cleanup_pending");
        assert!(!att_after.blacklisted);
        assert!(
            store
                .list_blacklisted_fingerprints(sub_id)
                .await
                .unwrap()
                .is_empty()
        );

        // Only Ep1 (fulfilled) and Ep2 (reverted) claims were released; Ep3 claim on the same
        // attempt MUST remain untouched.
        let remaining_claims = store
            .list_active_episode_claims(Some(sub_id), 20)
            .await
            .unwrap();
        assert_eq!(remaining_claims.len(), 1);
        assert_eq!(remaining_claims[0].episode, 3);

        let (acts, _) = store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        assert!(
            acts.iter()
                .any(|a| a.event_type == "organize_partial_missing")
        );
        assert!(
            !acts
                .iter()
                .any(|a| a.event_type == "organize_no_matched_files")
        );
    }

    #[tokio::test]
    async fn wave23_a2_poll_organizing_zero_fulfilled_blacklists_and_preserves_cleanup_pending() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 1396,
                imdb_id: "tt0903747".into(),
                douban_id: String::new(),
                title: "绝命毒师".into(),
                original_title: "Breaking Bad".into(),
                year: 2008,
                status: "Ended".into(),
                release_date: "2008-01-20".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        for ep in 1..=3 {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "episode".into(),
                    season_number: 1,
                    episode_number: ep,
                    in_scope: true,
                    air_date: format!("2008-01-{:02}", 19 + ep),
                    status: "organizing".into(),
                    search_attempts: 1,
                    current_file_path: format!("/Inbox/ep-{ep}"),
                    current_storage_id: "115".into(),
                    active_info_hash: if ep <= 2 {
                        "empty_pt_pack_hash".into()
                    } else {
                        String::new()
                    },
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let w1_id = wanted.iter().find(|w| w.episode_number == 1).unwrap().id;
        let w2_id = wanted.iter().find(|w| w.episode_number == 2).unwrap().id;
        let w3_id = wanted.iter().find(|w| w.episode_number == 3).unwrap().id;

        // PT pack attempt already in `cleanup_pending` (seed_guard active)
        let pt_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-empty-pt-pack".into(),
                units_json: serde_json::to_string(&vec![w1_id, w2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                info_hash: "empty_pt_pack_hash".into(),
                save_path: "/downloads/bb-s01".into(),
                pipeline_job_id: Some(702),
                status: "cleanup_pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        for wid in [w1_id, w2_id] {
            save_wanted_selection_state(
                &store,
                wid,
                Some(&WantedSelectionState {
                    active_attempt_id: Some(pt_att_id),
                    pipeline_job_id: Some(702),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        }

        // Non-cleanup_pending cloud attempt (e.g. `imported`)
        let cloud_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-empty-cloud".into(),
                units_json: serde_json::to_string(&vec![w3_id]).unwrap(),
                delivery_method: "cloud_share".into(),
                owned_by_hexgate: true,
                target_storage_id: "115".into(),
                pipeline_job_id: Some(703),
                status: "imported".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        save_wanted_selection_state(
            &store,
            w3_id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(cloud_att_id),
                pipeline_job_id: Some(703),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let mut insps = HashMap::new();
        insps.insert(
            702,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![], // 0 matched files!
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        insps.insert(
            703,
            PipelineJobInspection {
                status: "succeeded".into(),
                used_organizer: true,
                organized_files: vec![], // 0 matched files!
                error_code: String::new(),
                error_message: String::new(),
            },
        );
        let wash_backend = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: false,
            enqueued: Mutex::new(Vec::new()),
        };

        let rep = orch
            .poll_organizing_wanted(&wash_backend, now)
            .await
            .unwrap();
        assert_eq!(rep.checked, 3);
        assert_eq!(rep.fulfilled, 0);
        assert_eq!(rep.normal_reverted, 3);

        for wid in [w1_id, w2_id, w3_id] {
            let w_after = store.get_wanted_item(wid).await.unwrap().unwrap();
            assert_eq!(w_after.status, "wanted");
            assert!(w_after.current_file_path.is_empty());
            assert!(w_after.active_info_hash.is_empty());
            assert!(
                load_wanted_selection_state(&store, wid)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        // PT attempt had 0 fulfilled -> blacklisted = true, BUT status stays `cleanup_pending`
        // so `seed_guard` auto-cleanup still runs!
        let pt_after = store
            .get_subscription_attempt(pt_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pt_after.status, "cleanup_pending");
        assert!(pt_after.blacklisted);
        assert!(!pt_after.failure_reason.is_empty());

        // Non-cleanup_pending attempt transitions to `failed` + `blacklisted = true`.
        let cloud_after = store
            .get_subscription_attempt(cloud_att_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cloud_after.status, "failed");
        assert!(cloud_after.blacklisted);
        assert!(!cloud_after.failure_reason.is_empty());

        let blacklisted = store.list_blacklisted_fingerprints(sub_id).await.unwrap();
        assert!(blacklisted.contains("fp-empty-pt-pack"));
        assert!(blacklisted.contains("fp-empty-cloud"));

        let (acts, _) = store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        assert!(
            acts.iter()
                .any(|a| a.event_type == "organize_no_matched_files")
        );
    }

    #[tokio::test]
    async fn wave24_a2_per_unit_upgrade_isolates_mixed_missing_and_multi_episode_wash() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "人生切割术".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let mk_wanted =
            |ep: i64, status: &str, storage: &str, path: &str| SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: ep,
                in_scope: true,
                air_date: "2022-02-18".into(),
                status: status.into(),
                search_attempts: 0,
                current_file_path: path.into(),
                current_storage_id: storage.into(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            };
        store
            .upsert_wanted_item(&mk_wanted(1, "wanted", "", ""))
            .await
            .unwrap();
        store
            .upsert_wanted_item(&mk_wanted(
                2,
                "fulfilled",
                "115-main",
                "/Media/TV/Severance/S01E02.720p.mkv",
            ))
            .await
            .unwrap();
        store
            .upsert_wanted_item(&mk_wanted(
                3,
                "fulfilled",
                "115-alt",
                "/Media/TV/Severance/S01E03.1080p.mkv",
            ))
            .await
            .unwrap();
        store
            .upsert_wanted_item(&mk_wanted(4, "wanted", "", ""))
            .await
            .unwrap();

        let wanted_rows = store.list_wanted_items(sub_id).await.unwrap();
        let wid = |ep: i64| {
            wanted_rows
                .iter()
                .find(|w| w.episode_number == ep)
                .unwrap()
                .id
        };
        let (w1_missing, w2_wash, w3_wash, w4_missing_omitted) = (wid(1), wid(2), wid(3), wid(4));

        let snap_id = store
            .create_share_transfer_snapshot(&hexgate_db::ShareTransferSnapshotRow {
                pipeline_job_id: 0,
                share_code: "sw_mixed_pack".into(),
                save_path: "/Inbox/Severance.S01.2160p".into(),
                task_index: 0,
                top_level_json: r#"["Severance.S01.2160p"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let q720 = QualitySnapshot {
            resolution: "720p".into(),
            source_tier: "webdl".into(),
            ..Default::default()
        };
        let q1080 = QualitySnapshot {
            resolution: "1080p".into(),
            source_tier: "webdl".into(),
            ..Default::default()
        };
        let q2160 = QualitySnapshot {
            resolution: "2160p".into(),
            source_tier: "bluray".into(),
            ..Default::default()
        };

        let mut per_unit_upgrade = HashMap::new();
        per_unit_upgrade.insert(
            w1_missing,
            UnitUpgradeMeta {
                is_upgrade: false,
                upgrade_from_storage_id: "should-ignore".into(),
                upgrade_from_file_path: "/should/not/pollute.mkv".into(),
                upgrade_from_quality: Some(q720.clone()),
            },
        );
        per_unit_upgrade.insert(
            w2_wash,
            UnitUpgradeMeta {
                is_upgrade: true,
                upgrade_from_storage_id: "115-main".into(),
                upgrade_from_file_path: "/Media/TV/Severance/S01E02.720p.mkv".into(),
                upgrade_from_quality: Some(q720.clone()),
            },
        );
        per_unit_upgrade.insert(
            w3_wash,
            UnitUpgradeMeta {
                is_upgrade: true,
                upgrade_from_storage_id: "115-alt".into(),
                upgrade_from_file_path: "/Media/TV/Severance/S01E03.1080p.mkv".into(),
                upgrade_from_quality: Some(q1080.clone()),
            },
        );

        let rec = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    wanted_ids: vec![w1_missing, w2_wash, w3_wash, w4_missing_omitted],
                    delivery_channel: "115_share".into(),
                    candidate_fingerprint: "fp-season-pack-mixed".into(),
                    download_hash: "sw_mixed_pack".into(),
                    remote_path: "/Inbox/Severance.S01.2160p".into(),
                    snapshot_id: snap_id,
                    target_quality: Some(q2160.clone()),
                    // Scalar flag intentionally true to prove non-empty per_unit_upgrade isolates missing units
                    is_upgrade: true,
                    upgrade_from_storage_id: "scalar-should-not-leak".into(),
                    upgrade_from_file_path: "/scalar/should/not/leak.mkv".into(),
                    per_unit_upgrade,
                    create_pipeline_job_for_cloud: true,
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();

        let job_id = rec.pipeline_job_id.expect("instant cloud job created");
        let job = store.get_media_pipeline_job(job_id).await.unwrap().unwrap();
        assert!(
            job.overwrite_existing,
            "mixed batch with non-followup upgrade units must enable overwrite_existing"
        );

        // Missing units (explicit false & omitted) MUST NOT be polluted with upgrade metadata
        for wid_id in [w1_missing, w4_missing_omitted] {
            let w_row = store.get_wanted_item(wid_id).await.unwrap().unwrap();
            assert_eq!(w_row.current_file_path, "/Inbox/Severance.S01.2160p");
            let sel = load_wanted_selection_state(&store, wid_id)
                .await
                .unwrap()
                .unwrap();
            assert!(!sel.upgrade_pending);
            assert!(sel.upgrade_from_storage_id.is_empty());
            assert!(sel.upgrade_from_file_path.is_empty());
            assert!(sel.upgrade_from_quality.is_none());
            assert!(sel.upgrade_target_quality.is_none());
        }

        // Wash units MUST each preserve their own distinct old storage, path & quality
        let w2_row = store.get_wanted_item(w2_wash).await.unwrap().unwrap();
        assert_eq!(
            w2_row.current_file_path,
            "/Media/TV/Severance/S01E02.720p.mkv"
        );
        let sel2 = load_wanted_selection_state(&store, w2_wash)
            .await
            .unwrap()
            .unwrap();
        assert!(sel2.upgrade_pending);
        assert_eq!(sel2.upgrade_from_storage_id, "115-main");
        assert_eq!(
            sel2.upgrade_from_file_path,
            "/Media/TV/Severance/S01E02.720p.mkv"
        );
        assert_eq!(
            sel2.upgrade_from_quality
                .as_ref()
                .map(|q| q.resolution.as_str()),
            Some("720p")
        );
        assert_eq!(
            sel2.upgrade_target_quality
                .as_ref()
                .map(|q| q.resolution.as_str()),
            Some("2160p")
        );

        let w3_row = store.get_wanted_item(w3_wash).await.unwrap().unwrap();
        assert_eq!(
            w3_row.current_file_path,
            "/Media/TV/Severance/S01E03.1080p.mkv"
        );
        let sel3 = load_wanted_selection_state(&store, w3_wash)
            .await
            .unwrap()
            .unwrap();
        assert!(sel3.upgrade_pending);
        assert_eq!(sel3.upgrade_from_storage_id, "115-alt");
        assert_eq!(
            sel3.upgrade_from_file_path,
            "/Media/TV/Severance/S01E03.1080p.mkv"
        );
        assert_eq!(
            sel3.upgrade_from_quality
                .as_ref()
                .map(|q| q.resolution.as_str()),
            Some("1080p")
        );

        // any_unit_has_upgrade returns true for mixed batch and false when only part-followup is pending
        assert!(
            orch.any_unit_has_upgrade(&[w1_missing, w2_wash])
                .await
                .unwrap()
        );
        let mut sel2_followup = sel2.clone();
        sel2_followup.part_followup_pending = true;
        save_wanted_selection_state(&store, w2_wash, Some(&sel2_followup))
            .await
            .unwrap();
        assert!(
            !orch
                .any_unit_has_upgrade(&[w1_missing, w2_wash])
                .await
                .unwrap(),
            "part-followup unit must not trigger overwrite_existing"
        );
    }

    #[tokio::test]
    async fn wave24_a2_owned_by_hexgate_preserved_in_dispatch_and_trial_already_exists() {
        struct ExistingSeedTrialBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            trial_files: Vec<PtTorrentFile>,
            captured_total_files: Mutex<Vec<usize>>,
            deleted: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl PtDeliveryBackend for ExistingSeedTrialBackend {
            async fn get_torrent(
                &self,
                _downloader_id: &str,
                info_hash: &str,
                _include_files: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }
            async fn inspect_trial_torrent_files(
                &self,
                _downloader_id: &str,
                _candidate: &ResourceCandidateRow,
            ) -> Result<Vec<PtTorrentFile>> {
                Ok(self.trial_files.clone())
            }
            async fn add_trial_torrent(
                &self,
                _downloader_id: &str,
                _candidate: &ResourceCandidateRow,
                _selected_files: &[i64],
                total_files: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.captured_total_files.lock().unwrap().push(total_files);
                Ok(TrialTorrentSubmitResult {
                    info_hash: "user_existing_seed_hash".into(),
                    already_exists: true,
                })
            }
            async fn delete_tasks(
                &self,
                _downloader_id: &str,
                hashes: &[String],
                _delete_files: bool,
            ) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _downloader_id: &str,
                save_path: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: save_path.to_owned(),
                    reason: String::new(),
                })
            }
            async fn stage_and_upload(
                &self,
                req: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                    snapshot_id: 55,
                    staged_file_count: 1,
                    used_hardlink: true,
                })
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 120,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "人生切割术".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_media_seasons(
                media_id,
                &[MediaSeasonRow {
                    media_item_id: media_id,
                    season_number: 1,
                    name: "Season 1".into(),
                    episode_count: 4,
                    air_date: "2022-02-18".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        for ep in [1_i64, 2_i64] {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "tv".into(),
                    season_number: 1,
                    episode_number: ep,
                    in_scope: true,
                    air_date: "2022-02-18".into(),
                    status: "wanted".into(),
                    search_attempts: 0,
                    current_file_path: String::new(),
                    current_storage_id: String::new(),
                    active_info_hash: String::new(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let wanted_rows = store.list_wanted_items(sub_id).await.unwrap();
        let w1 = wanted_rows
            .iter()
            .find(|w| w.episode_number == 1)
            .unwrap()
            .id;
        let w2 = wanted_rows
            .iter()
            .find(|w| w.episode_number == 2)
            .unwrap()
            .id;

        // 1. record_delivery_dispatch honors owned_by_hexgate = Some(false) and defaults None -> true
        let r_user_owned = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    wanted_ids: vec![w1],
                    delivery_channel: "downloader:qb-1".into(),
                    candidate_fingerprint: "fp-user-existing".into(),
                    download_hash: "hash_user_existing".into(),
                    owned_by_hexgate: Some(false),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        let att_user = store
            .get_subscription_attempt(r_user_owned.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert!(!att_user.owned_by_hexgate);

        let r_default_owned = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    wanted_ids: vec![w2],
                    delivery_channel: "downloader:qb-1".into(),
                    candidate_fingerprint: "fp-default-owned".into(),
                    download_hash: "orig_stalled_hash_w2".into(),
                    owned_by_hexgate: None,
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        let mut att_orig = store
            .get_subscription_attempt(r_default_owned.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert!(att_orig.owned_by_hexgate);
        att_orig.stalled_since = Some((now - ChronoDuration::minutes(20)).to_rfc3339());
        store.save_subscription_attempt(&att_orig).await.unwrap();

        // 2. Alternate candidate whose add_trial_torrent returns already_exists = true
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-alt-already-exists".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Severance.S01.Complete.2022.1080p.WEB-DL.H264.中字".into(),
                download_url: "https://pt.example/download.php?id=9001&passkey=abc".into(),
                tmdb_id: 95396,
                info_hash: "user_existing_seed_hash".into(),
                size_bytes: 8_000_000_000,
                seeders: Some(50),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut torrents = HashMap::new();
        torrents.insert(
            "orig_stalled_hash_w2".into(),
            PtTorrentStatus {
                info_hash: "orig_stalled_hash_w2".into(),
                state: "stalledDL".into(),
                save_path: "/downloads/tv".into(),
                ..Default::default()
            },
        );
        torrents.insert(
            "hash_user_existing".into(),
            PtTorrentStatus {
                info_hash: "hash_user_existing".into(),
                state: "downloading".into(),
                download_speed: 1024,
                save_path: "/downloads/tv".into(),
                ..Default::default()
            },
        );
        let backend = ExistingSeedTrialBackend {
            torrents: Mutex::new(torrents),
            trial_files: vec![
                PtTorrentFile {
                    index: 0,
                    name: "Severance.S01E01.1080p.mkv".into(),
                    size: 1_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 1,
                    name: "Severance.S01E02.1080p.mkv".into(),
                    size: 1_000_000_000,
                    ..Default::default()
                },
            ],
            captured_total_files: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
        };

        let rep1 = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep1.trial_started, 1);
        assert_eq!(*backend.captured_total_files.lock().unwrap(), vec![2]);

        let trials = store
            .list_attempts_by_statuses(Some("pt_upload"), &["trial"])
            .await
            .unwrap();
        assert_eq!(trials.len(), 1);
        let mut trial = trials[0].clone();
        assert_eq!(trial.info_hash, "user_existing_seed_hash");
        assert!(
            !trial.owned_by_hexgate,
            "already_exists = true MUST set owned_by_hexgate = false"
        );

        // 3. When that already-existing trial stalls out, it MUST NOT delete the user's seed
        trial.stalled_since = Some((now - ChronoDuration::minutes(20)).to_rfc3339());
        store.save_subscription_attempt(&trial).await.unwrap();
        backend.torrents.lock().unwrap().insert(
            "user_existing_seed_hash".into(),
            PtTorrentStatus {
                info_hash: "user_existing_seed_hash".into(),
                state: "stalledDL".into(),
                save_path: "/downloads/tv".into(),
                ..Default::default()
            },
        );

        let rep2 = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep2.trial_failed, 1);
        assert!(
            backend.deleted.lock().unwrap().is_empty(),
            "user-owned pre-existing seed must NEVER be deleted on trial stall"
        );
    }

    #[tokio::test]
    async fn wave24_a2_trial_intercepts_video_torrent_with_empty_selection_and_falls_through() {
        struct MismatchThenGoodTrialBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            files_by_fp: HashMap<String, Vec<PtTorrentFile>>,
            submitted: Mutex<Vec<(String, Vec<i64>, usize)>>,
        }

        #[async_trait]
        impl PtDeliveryBackend for MismatchThenGoodTrialBackend {
            async fn get_torrent(
                &self,
                _downloader_id: &str,
                info_hash: &str,
                _include_files: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }
            async fn inspect_trial_torrent_files(
                &self,
                _downloader_id: &str,
                candidate: &ResourceCandidateRow,
            ) -> Result<Vec<PtTorrentFile>> {
                Ok(self
                    .files_by_fp
                    .get(&candidate.fingerprint)
                    .cloned()
                    .unwrap_or_default())
            }
            async fn add_trial_torrent(
                &self,
                _downloader_id: &str,
                candidate: &ResourceCandidateRow,
                selected_files: &[i64],
                total_files: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.submitted.lock().unwrap().push((
                    candidate.fingerprint.clone(),
                    selected_files.to_vec(),
                    total_files,
                ));
                Ok(TrialTorrentSubmitResult {
                    info_hash: format!("hash_{}", candidate.fingerprint),
                    already_exists: false,
                })
            }
            async fn delete_tasks(
                &self,
                _downloader_id: &str,
                _hashes: &[String],
                _delete_files: bool,
            ) -> Result<()> {
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _downloader_id: &str,
                save_path: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: save_path.to_owned(),
                    reason: String::new(),
                })
            }
            async fn stage_and_upload(
                &self,
                req: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                    snapshot_id: 66,
                    staged_file_count: 1,
                    used_hardlink: true,
                })
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 120,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "人生切割术".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_media_seasons(
                media_id,
                &[MediaSeasonRow {
                    media_item_id: media_id,
                    season_number: 1,
                    name: "Season 1".into(),
                    episode_count: 4,
                    air_date: "2022-02-18".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 3,
                in_scope: true,
                air_date: "2022-02-18".into(),
                status: "grabbed".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: "orig_stalled_ep3".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let w3 = store.list_wanted_items(sub_id).await.unwrap()[0].id;

        store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-orig-ep3".into(),
                units_json: serde_json::to_string(&vec![w3]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "orig_stalled_ep3".into(),
                save_path: "/downloads/tv".into(),
                status: "active".into(),
                stalled_since: Some((now - ChronoDuration::minutes(20)).to_rfc3339()),
                ..Default::default()
            })
            .await
            .unwrap();

        // Higher-scored 2160p candidate whose torrent video files do NOT contain E03
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-bad-pack-2160p".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Severance.S01.Complete.2022.2160p.WEB-DL.H265.中字".into(),
                download_url: "https://pt.example/download.php?id=1001&passkey=abc".into(),
                tmdb_id: 95396,
                info_hash: "hash_bad_2160p".into(),
                size_bytes: 12_000_000_000,
                seeders: Some(100),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        // Lower-scored 1080p candidate whose torrent files DO contain E03 (index 2 of 3)
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-good-pack-1080p".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Severance.S01.Complete.2022.1080p.WEB-DL.H264.中字".into(),
                download_url: "https://pt.example/download.php?id=1002&passkey=abc".into(),
                tmdb_id: 95396,
                info_hash: "hash_good_1080p".into(),
                size_bytes: 8_000_000_000,
                seeders: Some(40),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut torrents = HashMap::new();
        torrents.insert(
            "orig_stalled_ep3".into(),
            PtTorrentStatus {
                info_hash: "orig_stalled_ep3".into(),
                state: "stalledDL".into(),
                save_path: "/downloads/tv".into(),
                ..Default::default()
            },
        );
        let mut files_by_fp = HashMap::new();
        files_by_fp.insert(
            "fp-bad-pack-2160p".into(),
            vec![
                PtTorrentFile {
                    index: 0,
                    name: "Severance.S01E01.2160p.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 1,
                    name: "Severance.S01E02.2160p.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
            ],
        );
        files_by_fp.insert(
            "fp-good-pack-1080p".into(),
            vec![
                PtTorrentFile {
                    index: 0,
                    name: "Severance.S01E01.1080p.mkv".into(),
                    size: 1_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 1,
                    name: "Severance.S01E02.1080p.mkv".into(),
                    size: 1_000_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 2,
                    name: "Severance.S01E03.1080p.mkv".into(),
                    size: 1_000_000_000,
                    ..Default::default()
                },
            ],
        );
        let backend = MismatchThenGoodTrialBackend {
            torrents: Mutex::new(torrents),
            files_by_fp,
            submitted: Mutex::new(Vec::new()),
        };

        let rep = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep.trial_started, 1);

        let submitted = backend.submitted.lock().unwrap().clone();
        assert_eq!(
            submitted,
            vec![("fp-good-pack-1080p".into(), vec![2], 3)],
            "mismatched video torrent must be intercepted (never submitted full-pack) and fall through to next candidate"
        );

        let (acts, _) = store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        assert!(acts.iter().any(|a| a.event_type == "pt_file_mismatch"));
        assert!(acts.iter().any(|a| a.event_type == "pt_trial_started"));
    }

    #[tokio::test]
    async fn wave24_a2_same_info_hash_guard_on_trial_submit_cancel_sibling_and_stall_delete() {
        struct SameHashGuardBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            submit_hash: String,
            deleted: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl PtDeliveryBackend for SameHashGuardBackend {
            async fn get_torrent(
                &self,
                _downloader_id: &str,
                info_hash: &str,
                _include_files: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }
            async fn add_trial_torrent(
                &self,
                _downloader_id: &str,
                _candidate: &ResourceCandidateRow,
                _selected_files: &[i64],
                _total_files: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                Ok(TrialTorrentSubmitResult {
                    info_hash: self.submit_hash.clone(),
                    already_exists: true,
                })
            }
            async fn delete_tasks(
                &self,
                _downloader_id: &str,
                hashes: &[String],
                _delete_files: bool,
            ) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _downloader_id: &str,
                save_path: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: save_path.to_owned(),
                    reason: String::new(),
                })
            }
            async fn stage_and_upload(
                &self,
                req: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: format!("/Inbox/pt-{}", req.attempt_id),
                    snapshot_id: 88,
                    staged_file_count: 1,
                    used_hardlink: true,
                })
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let cfg = SubscriptionConfig {
            stalled_minutes_before_replace: 10,
            stalled_minutes_before_fallback: 120,
            ..Default::default()
        };
        let orch = PostDeliveryOrchestrator::new(store.clone(), cfg);
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 27205,
                imdb_id: "tt1375666".into(),
                douban_id: String::new(),
                title: "盗梦空间".into(),
                original_title: "Inception".into(),
                year: 2010,
                status: "Released".into(),
                release_date: "2010-07-16".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "grabbed".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: "orig_same_hash_123".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let w_movie = store.list_wanted_items(sub_id).await.unwrap()[0].id;

        // Part A: Submit-time same info_hash protection (candidate has empty info_hash in DB,
        // but downloader resolves to same info_hash as old_att)
        let orig_a_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-orig-a".into(),
                units_json: serde_json::to_string(&vec![w_movie]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "orig_same_hash_123".into(),
                save_path: "/downloads/movies".into(),
                status: "active".into(),
                stalled_since: Some((now - ChronoDuration::minutes(20)).to_rfc3339()),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-alt-same-hash".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Inception.2010.1080p.BluRay.x264.中字".into(),
                download_url: "https://pt.example/download.php?id=5555&passkey=abc".into(),
                tmdb_id: 27205,
                info_hash: String::new(),
                size_bytes: 10_000_000_000,
                seeders: Some(50),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut torrents_a = HashMap::new();
        torrents_a.insert(
            "orig_same_hash_123".into(),
            PtTorrentStatus {
                info_hash: "orig_same_hash_123".into(),
                state: "stalledDL".into(),
                save_path: "/downloads/movies".into(),
                ..Default::default()
            },
        );
        let backend_a = SameHashGuardBackend {
            torrents: Mutex::new(torrents_a),
            submit_hash: "ORIG_SAME_HASH_123".into(),
            deleted: Mutex::new(Vec::new()),
        };

        let rep_a = orch.poll_pt_attempts(&backend_a, now).await.unwrap();
        assert_eq!(rep_a.trial_started, 0);
        assert!(
            store
                .list_attempts_by_statuses(Some("pt_upload"), &["trial"])
                .await
                .unwrap()
                .is_empty(),
            "same info_hash submit must NOT create a trial attempt row"
        );
        assert_eq!(
            store
                .get_subscription_attempt(orig_a_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert!(backend_a.deleted.lock().unwrap().is_empty());

        // Part B: cancel_sibling_trials guards against deleting same info_hash or non-owned trial
        let mut orig_b = store
            .get_subscription_attempt(orig_a_id)
            .await
            .unwrap()
            .unwrap();
        orig_b.status = "replacement_pending".into();
        store.save_subscription_attempt(&orig_b).await.unwrap();

        let tr_same_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-tr-same".into(),
                units_json: serde_json::to_string(&vec![w_movie]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "ORIG_SAME_HASH_123".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(orig_a_id),
                ..Default::default()
            })
            .await
            .unwrap();
        let tr_distinct_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-tr-distinct".into(),
                units_json: serde_json::to_string(&vec![w_movie]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "distinct_trial_hash_999".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(orig_a_id),
                ..Default::default()
            })
            .await
            .unwrap();
        let tr_not_owned_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-tr-user-owned".into(),
                units_json: serde_json::to_string(&vec![w_movie]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: false,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "user_owned_trial_hash".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(orig_a_id),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut torrents_b = HashMap::new();
        torrents_b.insert(
            "orig_same_hash_123".into(),
            PtTorrentStatus {
                info_hash: "orig_same_hash_123".into(),
                state: "seeding".into(),
                progress: 1.0,
                save_path: "/downloads/movies".into(),
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "Inception.2010.mkv".into(),
                    size: 1_000_000_000,
                    selected: true,
                    progress: 1.0,
                }],
                ..Default::default()
            },
        );
        let backend_b = SameHashGuardBackend {
            torrents: Mutex::new(torrents_b),
            submit_hash: String::new(),
            deleted: Mutex::new(Vec::new()),
        };

        let cancelled = orch
            .cancel_sibling_trials(&orig_b, &backend_b)
            .await
            .unwrap();
        assert_eq!(cancelled.len(), 3);
        assert_eq!(
            *backend_b.deleted.lock().unwrap(),
            vec!["distinct_trial_hash_999".to_owned()],
            "cancel_sibling_trials must ONLY delete owned trial with distinct info_hash"
        );
        for tid in [tr_same_id, tr_distinct_id, tr_not_owned_id] {
            let row = store.get_subscription_attempt(tid).await.unwrap().unwrap();
            assert_eq!(row.status, "cancelled");
            assert!(!row.blacklisted);
        }

        // Part C: Stalled trial deletion path MUST NOT delete when trial shares orig info_hash
        let stalled_tr_same_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-stalled-tr-same".into(),
                units_json: serde_json::to_string(&vec![w_movie]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb-1".into(),
                info_hash: "ORIG_SAME_HASH_123".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(orig_a_id),
                stalled_since: Some((now - ChronoDuration::minutes(20)).to_rfc3339()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut torrents_c = HashMap::new();
        torrents_c.insert(
            "orig_same_hash_123".into(),
            PtTorrentStatus {
                info_hash: "orig_same_hash_123".into(),
                state: "stalledDL".into(),
                save_path: "/downloads/movies".into(),
                ..Default::default()
            },
        );
        torrents_c.insert(
            "ORIG_SAME_HASH_123".into(),
            PtTorrentStatus {
                info_hash: "ORIG_SAME_HASH_123".into(),
                state: "stalledDL".into(),
                save_path: "/downloads/movies".into(),
                ..Default::default()
            },
        );
        let backend_c = SameHashGuardBackend {
            torrents: Mutex::new(torrents_c),
            submit_hash: String::new(),
            deleted: Mutex::new(Vec::new()),
        };

        let rep_c = orch.poll_pt_attempts(&backend_c, now).await.unwrap();
        assert_eq!(rep_c.trial_failed, 1);
        assert!(
            backend_c.deleted.lock().unwrap().is_empty(),
            "stalled trial sharing orig info_hash must NEVER delete torrent"
        );
        assert_eq!(
            store
                .get_subscription_attempt(stalled_tr_same_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            store
                .get_subscription_attempt(orig_a_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
    }

    #[tokio::test]
    async fn wave25_d3_mixed_followup_and_upgrade_preserves_overwrite_and_library_paths() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 25001,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Mixed Show".into(),
                original_title: "Mixed Show".into(),
                year: 2025,
                status: "Returning Series".into(),
                release_date: "2025-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2025-01-01".into(),
                status: "fulfilled".into(),
                search_attempts: 0,
                current_file_path: "/Media/TV/Mixed Show/S01E01.Part1.mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 1,
                episode_number: 2,
                in_scope: true,
                air_date: "2025-01-08".into(),
                status: "fulfilled".into(),
                search_attempts: 0,
                current_file_path: "/Media/TV/Mixed Show/S01E02.1080p.mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let seeded = store.list_wanted_items(sub_id).await.unwrap();
        let e1_id = seeded
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .unwrap()
            .id;
        let e2_id = seeded
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 2)
            .unwrap()
            .id;

        let mut per_unit_upgrade = HashMap::new();
        per_unit_upgrade.insert(
            e2_id,
            UnitUpgradeMeta {
                is_upgrade: true,
                upgrade_from_storage_id: "115-main".into(),
                upgrade_from_file_path: "/Media/TV/Mixed Show/S01E02.1080p.mkv".into(),
                upgrade_from_quality: None,
            },
        );
        let mut per_unit_part_followup = HashMap::new();
        per_unit_part_followup.insert(e1_id, true);
        per_unit_part_followup.insert(e2_id, false);

        let rec = orch
            .record_delivery_dispatch(
                &DeliveryDispatchRecordInput {
                    subscription_id: sub_id,
                    units: vec![(1, 1), (1, 2)],
                    wanted_ids: vec![e1_id, e2_id],
                    delivery_channel: "cloud_share".into(),
                    candidate_fingerprint: "fp-w25-mix".into(),
                    target_storage_id: "115-main".into(),
                    remote_path: "/HexGate收件箱/batch_1".into(),
                    is_upgrade: true,
                    per_unit_upgrade,
                    part_followup_pending: true,
                    per_unit_part_followup,
                    active_part_nums: vec![2],
                    create_pipeline_job_for_cloud: true,
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();

        let job = store
            .get_media_pipeline_job(rec.pipeline_job_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            job.overwrite_existing,
            "mixed batch containing both a followup unit and an upgrade unit must preserve overwrite_existing=true"
        );

        let items = store.list_wanted_items(sub_id).await.unwrap();
        let w1 = items.iter().find(|w| w.id == e1_id).unwrap();
        let w2 = items.iter().find(|w| w.id == e2_id).unwrap();
        assert_eq!(
            w1.current_file_path, "/Media/TV/Mixed Show/S01E01.Part1.mkv",
            "followup unit must preserve existing library file path rather than inbox dir"
        );
        assert_eq!(
            w2.current_file_path, "/Media/TV/Mixed Show/S01E02.1080p.mkv",
            "upgrade unit must preserve existing library file path rather than inbox dir"
        );

        let sel1 = load_wanted_selection_state(&store, e1_id)
            .await
            .unwrap()
            .unwrap();
        let sel2 = load_wanted_selection_state(&store, e2_id)
            .await
            .unwrap()
            .unwrap();
        assert!(sel1.part_followup_pending);
        assert!(!sel2.part_followup_pending);
        assert!(sel2.upgrade_pending);

        // Also verify handle_completed_pt_attempt preserves current_file_path for upgrade/followup
        let pt_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                units_json: serde_json::to_string(&vec![e1_id, e2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "pt_done_hash_w25".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        struct CompletedPtBackend;
        #[async_trait]
        impl PtDeliveryBackend for CompletedPtBackend {
            async fn get_torrent(
                &self,
                _: &str,
                hash: &str,
                _: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(Some(PtTorrentStatus {
                    info_hash: hash.to_owned(),
                    state: "uploading".into(),
                    progress: 1.0,
                    save_path: "/downloads/show".into(),
                    ..Default::default()
                }))
            }
            async fn add_trial_torrent(
                &self,
                _: &str,
                _: &ResourceCandidateRow,
                _: &[i64],
                _: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                unreachable!()
            }
            async fn delete_tasks(&self, _: &str, _: &[String], _: bool) -> Result<()> {
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _: &str,
                _: &str,
            ) -> Result<LandingCheckResult> {
                Ok(LandingCheckResult {
                    readable: true,
                    local_dir: "/downloads/show".into(),
                    reason: String::new(),
                })
            }
            async fn stage_and_upload(
                &self,
                _: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                Ok(PtStageUploadOutcome {
                    remote_path: "/HexGate收件箱/pt_attempt_w25".into(),
                    snapshot_id: 99,
                    staged_file_count: 2,
                    used_hardlink: true,
                })
            }
        }
        let rep = orch
            .poll_pt_attempts(&CompletedPtBackend, Utc::now())
            .await
            .unwrap();
        assert_eq!(rep.staged_uploaded, 1);
        let items_after_pt = store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(
            items_after_pt
                .iter()
                .find(|w| w.id == e1_id)
                .unwrap()
                .current_file_path,
            "/Media/TV/Mixed Show/S01E01.Part1.mkv",
            "handle_completed_pt_attempt must not overwrite part_followup library path with inbox"
        );
        assert_eq!(
            items_after_pt
                .iter()
                .find(|w| w.id == e2_id)
                .unwrap()
                .current_file_path,
            "/Media/TV/Mixed Show/S01E02.1080p.mkv",
            "handle_completed_pt_attempt must not overwrite upgrade library path with inbox"
        );
        assert_eq!(
            store
                .get_subscription_attempt(pt_att_id)
                .await
                .unwrap()
                .unwrap()
                .remote_path,
            "/HexGate收件箱/pt_attempt_w25"
        );
    }

    #[tokio::test]
    async fn wave25_d3_trial_replacement_continues_on_error_same_hash_mismatch_and_selection_fail()
    {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 25002,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Trial Fallback Drama".into(),
                original_title: "Trial Fallback Drama".into(),
                year: 2025,
                status: "Returning Series".into(),
                release_date: "2025-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 1,
                episode_number: 3,
                in_scope: true,
                air_date: "2025-01-15".into(),
                status: "grabbed".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: "orig_stalled_hash".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let u1_id = store.list_wanted_items(sub_id).await.unwrap()[0].id;

        // Candidate 1 (highest quality_vector 2160p REMUX): add_trial_torrent errors
        // Candidate 2 (2160p WEB-DL): resolves to same hash as orig_stalled_hash
        // Candidate 3 (2160p WEBRip): post-submit live files contain video but mismatch wanted S01E03 -> clean & continue
        // Candidate 4 (1080p REMUX): post-submit live files match S01E03, apply_trial_file_selection fails -> clean & continue
        // Candidate 5 (1080p WEB-DL): post-submit live files match S01E03 and selection succeeds -> trial created!
        let specs = [
            (
                "c1",
                "Trial.Fallback.Drama.S01E03.2160p.REMUX.H265.中字",
                200,
            ),
            (
                "c2",
                "Trial.Fallback.Drama.S01E03.2160p.WEB-DL.H265.中字",
                150,
            ),
            (
                "c3",
                "Trial.Fallback.Drama.S01E03.2160p.WEBRip.H265.中字",
                100,
            ),
            (
                "c4",
                "Trial.Fallback.Drama.S01E03.1080p.REMUX.H265.中字",
                60,
            ),
            (
                "c5",
                "Trial.Fallback.Drama.S01E03.1080p.WEB-DL.H265.中字",
                30,
            ),
        ];
        for (fp, title, seeders) in specs {
            store
                .upsert_resource_candidate(&ResourceCandidateRow {
                    fingerprint: fp.into(),
                    source_instance_id: "pt-1".into(),
                    source_kind: "pt".into(),
                    provider: "pt".into(),
                    title: title.into(),
                    download_url: format!("magnet:?xt=urn:btih:{fp}"),
                    tmdb_id: 25002,
                    info_hash: String::new(),
                    size_bytes: 5_000_000_000,
                    seeders: Some(seeders),
                    hit_and_run: Some(false),
                    observed_at: now.to_rfc3339(),
                    last_seen_at: now.to_rfc3339(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }

        let old_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "orig_fp".into(),
                units_json: serde_json::to_string(&vec![u1_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "orig_stalled_hash".into(),
                status: "active".into(),
                created_at: (now - ChronoDuration::minutes(40)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut old_att = store
            .get_subscription_attempt(old_id)
            .await
            .unwrap()
            .unwrap();

        struct FallbackTrialBackend {
            submitted: Mutex<Vec<String>>,
            deleted: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl PtDeliveryBackend for FallbackTrialBackend {
            async fn get_torrent(
                &self,
                _: &str,
                info_hash: &str,
                _: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                let files = match info_hash {
                    "hash_c3_mismatch" => vec![PtTorrentFile {
                        index: 0,
                        name: "Trial.Fallback.Drama.S01E09.2160p.mkv".into(),
                        size: 2_000_000_000,
                        selected: true,
                        progress: 0.0,
                    }],
                    "hash_c4_selfail" | "hash_c5_ok" => vec![
                        PtTorrentFile {
                            index: 0,
                            name: "Trial.Fallback.Drama.S01E03.1080p.mkv".into(),
                            size: 1_500_000_000,
                            selected: true,
                            progress: 0.0,
                        },
                        PtTorrentFile {
                            index: 1,
                            name: "Trial.Fallback.Drama.S01E04.1080p.mkv".into(),
                            size: 1_500_000_000,
                            selected: true,
                            progress: 0.0,
                        },
                    ],
                    _ => Vec::new(),
                };
                Ok(Some(PtTorrentStatus {
                    info_hash: info_hash.to_owned(),
                    state: "downloading".into(),
                    files,
                    ..Default::default()
                }))
            }
            async fn add_trial_torrent(
                &self,
                _: &str,
                cand: &ResourceCandidateRow,
                _: &[i64],
                _: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.submitted
                    .lock()
                    .unwrap()
                    .push(cand.fingerprint.clone());
                match cand.fingerprint.as_str() {
                    "c1" => Err(HexError::Other("dead tracker".into())),
                    "c2" => Ok(TrialTorrentSubmitResult {
                        info_hash: "orig_stalled_hash".into(),
                        already_exists: true,
                    }),
                    "c3" => Ok(TrialTorrentSubmitResult {
                        info_hash: "hash_c3_mismatch".into(),
                        already_exists: false,
                    }),
                    "c4" => Ok(TrialTorrentSubmitResult {
                        info_hash: "hash_c4_selfail".into(),
                        already_exists: false,
                    }),
                    "c5" => Ok(TrialTorrentSubmitResult {
                        info_hash: "hash_c5_ok".into(),
                        already_exists: false,
                    }),
                    other => Err(HexError::Other(format!("unexpected {other}"))),
                }
            }
            async fn apply_trial_file_selection(
                &self,
                _: &str,
                info_hash: &str,
                _: &[i64],
            ) -> Result<()> {
                if info_hash == "hash_c4_selfail" {
                    return Err(HexError::Other("selection rpc failed".into()));
                }
                Ok(())
            }
            async fn delete_tasks(&self, _: &str, hashes: &[String], _: bool) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _: &str,
                _: &str,
            ) -> Result<LandingCheckResult> {
                unreachable!()
            }
            async fn stage_and_upload(
                &self,
                _: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                unreachable!()
            }
        }

        let backend = FallbackTrialBackend {
            submitted: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
        };
        let sub = store.get_subscription(sub_id).await.unwrap().unwrap();
        let started = orch
            .start_parallel_trial_replacement(&mut old_att, &sub, &backend, now)
            .await
            .unwrap();
        assert!(
            started,
            "must continue past submit failure, same-hash, mismatch, and selection failure to succeed on c5"
        );
        assert_eq!(
            *backend.submitted.lock().unwrap(),
            vec!["c1", "c2", "c3", "c4", "c5"],
            "must iterate through all higher-ranked failing/mismatched candidates in order before c5"
        );
        let deleted = backend.deleted.lock().unwrap().clone();
        assert_eq!(
            deleted,
            vec!["hash_c3_mismatch".to_owned(), "hash_c4_selfail".to_owned()],
            "owned mismatched and selection-failed live torrents must be deleted, never orig_stalled_hash"
        );
        let attempts = store.list_subscription_attempts(sub_id, 20).await.unwrap();
        let trial = attempts
            .iter()
            .find(|a| a.status == "trial")
            .expect("trial attempt must be created for c5");
        assert_eq!(trial.info_hash, "hash_c5_ok");
        assert_eq!(trial.selected_files_json, "[0]");
    }

    #[tokio::test]
    async fn wave26_d3_trial_replacement_already_exists_preserves_existing_file_selection() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 26001,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Existing Pack Drama".into(),
                original_title: "Existing Pack Drama".into(),
                year: 2025,
                status: "Returning Series".into(),
                release_date: "2025-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 1,
                episode_number: 2,
                in_scope: true,
                air_date: "2025-01-10".into(),
                status: "grabbed".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: "orig_stalled_w26".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let u2_id = store.list_wanted_items(sub_id).await.unwrap()[0].id;

        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-existing-pack-w26".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Existing.Pack.Drama.S01.Complete.2025.1080p.WEB-DL.H265.中字".into(),
                download_url: "magnet:?xt=urn:btih:existingpackw26".into(),
                tmdb_id: 26001,
                info_hash: String::new(),
                size_bytes: 8_000_000_000,
                seeders: Some(80),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        struct ExistingSelectionBackend {
            files: Vec<PtTorrentFile>,
            apply_calls: Mutex<Vec<(String, Vec<i64>)>>,
        }
        #[async_trait]
        impl PtDeliveryBackend for ExistingSelectionBackend {
            async fn get_torrent(
                &self,
                _: &str,
                info_hash: &str,
                _: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(Some(PtTorrentStatus {
                    info_hash: info_hash.to_owned(),
                    state: "downloading".into(),
                    files: self.files.clone(),
                    ..Default::default()
                }))
            }
            async fn add_trial_torrent(
                &self,
                _: &str,
                _: &ResourceCandidateRow,
                _: &[i64],
                _: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                Ok(TrialTorrentSubmitResult {
                    info_hash: "existing_pack_hash_w26".into(),
                    already_exists: true,
                })
            }
            async fn apply_trial_file_selection(
                &self,
                _: &str,
                info_hash: &str,
                selected_files: &[i64],
            ) -> Result<()> {
                self.apply_calls
                    .lock()
                    .unwrap()
                    .push((info_hash.to_owned(), selected_files.to_vec()));
                Ok(())
            }
            async fn delete_tasks(&self, _: &str, _: &[String], _: bool) -> Result<()> {
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _: &str,
                _: &str,
            ) -> Result<LandingCheckResult> {
                unreachable!()
            }
            async fn stage_and_upload(
                &self,
                _: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                unreachable!()
            }
        }

        let sub = store.get_subscription(sub_id).await.unwrap().unwrap();

        // Case 1: index 0 (S01E01) selected=true, index 1 (S01E02, wanted) selected=false ->
        // must send additive union [0, 1] to apply_trial_file_selection, while recording "[1]" for staging.
        let old1_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "orig_fp_w26_1".into(),
                units_json: serde_json::to_string(&vec![u2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "orig_stalled_w26".into(),
                status: "active".into(),
                created_at: (now - ChronoDuration::minutes(40)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut old1 = store
            .get_subscription_attempt(old1_id)
            .await
            .unwrap()
            .unwrap();
        let backend_union = ExistingSelectionBackend {
            files: vec![
                PtTorrentFile {
                    index: 0,
                    name: "Existing.Pack.Drama.S01E01.1080p.mkv".into(),
                    size: 1_500_000_000,
                    selected: true,
                    progress: 0.5,
                },
                PtTorrentFile {
                    index: 1,
                    name: "Existing.Pack.Drama.S01E02.1080p.mkv".into(),
                    size: 1_500_000_000,
                    selected: false,
                    progress: 0.0,
                },
            ],
            apply_calls: Mutex::new(Vec::new()),
        };

        let started_union = orch
            .start_parallel_trial_replacement(&mut old1, &sub, &backend_union, now)
            .await
            .unwrap();
        assert!(started_union);
        assert_eq!(
            *backend_union.apply_calls.lock().unwrap(),
            vec![("existing_pack_hash_w26".to_owned(), vec![0, 1])],
            "already_exists torrent must receive additive union [0, 1], never destructive [1] alone"
        );
        let attempts1 = store.list_subscription_attempts(sub_id, 20).await.unwrap();
        let trial1 = attempts1
            .iter()
            .find(|a| a.replaced_attempt_id == Some(old1_id))
            .expect("trial attempt must be created for union case");
        assert_eq!(trial1.selected_files_json, "[1]");
        assert!(!trial1.owned_by_hexgate);

        // Case 2: index 1 (S01E02, wanted) is ALREADY selected=true ->
        // apply_trial_file_selection must NOT be called at all, while recording "[1]" for staging.
        let old2_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "orig_fp_w26_2".into(),
                units_json: serde_json::to_string(&vec![u2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "orig_stalled_w26_2".into(),
                status: "active".into(),
                created_at: (now - ChronoDuration::minutes(40)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut old2 = store
            .get_subscription_attempt(old2_id)
            .await
            .unwrap()
            .unwrap();
        let backend_already_selected = ExistingSelectionBackend {
            files: vec![
                PtTorrentFile {
                    index: 0,
                    name: "Existing.Pack.Drama.S01E01.1080p.mkv".into(),
                    size: 1_500_000_000,
                    selected: true,
                    progress: 1.0,
                },
                PtTorrentFile {
                    index: 1,
                    name: "Existing.Pack.Drama.S01E02.1080p.mkv".into(),
                    size: 1_500_000_000,
                    selected: true,
                    progress: 0.2,
                },
            ],
            apply_calls: Mutex::new(Vec::new()),
        };

        let started_skip = orch
            .start_parallel_trial_replacement(&mut old2, &sub, &backend_already_selected, now)
            .await
            .unwrap();
        assert!(started_skip);
        assert!(
            backend_already_selected
                .apply_calls
                .lock()
                .unwrap()
                .is_empty(),
            "apply_trial_file_selection must NOT be called when all wanted indices are already selected"
        );
        let attempts2 = store.list_subscription_attempts(sub_id, 20).await.unwrap();
        let trial2 = attempts2
            .iter()
            .find(|a| a.replaced_attempt_id == Some(old2_id))
            .expect("trial attempt must be created for already-selected case");
        assert_eq!(trial2.selected_files_json, "[1]");
        assert!(!trial2.owned_by_hexgate);
    }

    #[tokio::test]
    async fn wave26_d3_poll_pt_replacement_pending_disappearance_preserves_live_trial_and_guard_prevents_stale_wipe()
     {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 26002,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Trial Shield Drama".into(),
                original_title: "Trial Shield Drama".into(),
                year: 2025,
                status: "Returning Series".into(),
                release_date: "2025-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "episode".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2025-01-05".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115-main".into(),
                active_info_hash: "old_gone_hash_w26".into(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let u1_id = store.list_wanted_items(sub_id).await.unwrap()[0].id;

        let old_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "old_fp_w26".into(),
                units_json: serde_json::to_string(&vec![u1_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "old_gone_hash_w26".into(),
                status: "replacement_pending".into(),
                created_at: (now - ChronoDuration::minutes(30)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();
        save_wanted_selection_state(
            &store,
            u1_id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(old_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let trial_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "trial_fp_w26".into(),
                units_json: serde_json::to_string(&vec![u1_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "live_trial_hash_w26".into(),
                status: "trial".into(),
                replaced_attempt_id: Some(old_id),
                created_at: (now - ChronoDuration::minutes(2)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        struct LiveTrialShieldBackend {
            torrents: Mutex<HashMap<String, PtTorrentStatus>>,
            deleted: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl PtDeliveryBackend for LiveTrialShieldBackend {
            async fn get_torrent(
                &self,
                _: &str,
                info_hash: &str,
                _: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self.torrents.lock().unwrap().get(info_hash).cloned())
            }
            async fn add_trial_torrent(
                &self,
                _: &str,
                _: &ResourceCandidateRow,
                _: &[i64],
                _: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                unreachable!()
            }
            async fn delete_tasks(&self, _: &str, hashes: &[String], _: bool) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _: &str,
                _: &str,
            ) -> Result<LandingCheckResult> {
                unreachable!()
            }
            async fn stage_and_upload(
                &self,
                _: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                unreachable!()
            }
        }

        // old_gone_hash_w26 is missing from downloader (get_torrent -> None);
        // live_trial_hash_w26 is downloading below promotion threshold.
        let mut torrents = HashMap::new();
        torrents.insert(
            "live_trial_hash_w26".into(),
            PtTorrentStatus {
                info_hash: "live_trial_hash_w26".into(),
                state: "downloading".into(),
                downloaded_bytes: 1_024 * 1024,
                download_speed: 512 * 1024,
                save_path: "/downloads/tv".into(),
                ..Default::default()
            },
        );
        let backend = LiveTrialShieldBackend {
            torrents: Mutex::new(torrents),
            deleted: Mutex::new(Vec::new()),
        };

        let rep1 = orch.poll_pt_attempts(&backend, now).await.unwrap();
        assert_eq!(rep1.trial_promoted, 0);
        assert_eq!(rep1.trial_failed, 0);

        let old_after_1 = store
            .get_subscription_attempt(old_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            old_after_1.status, "replacement_pending",
            "disappeared replacement_pending attempt must NOT fail while sibling trial is live"
        );
        let trial_after_1 = store
            .get_subscription_attempt(trial_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            trial_after_1.status, "trial",
            "live sibling trial must NOT be cancelled or deleted"
        );
        assert!(backend.deleted.lock().unwrap().is_empty());
        let u1_after_1 = store.get_wanted_item(u1_id).await.unwrap().unwrap();
        assert_eq!(
            u1_after_1.status, "grabbed",
            "wanted unit must NOT be reset to wanted while sibling trial is live"
        );
        assert_eq!(
            load_wanted_selection_state(&store, u1_id)
                .await
                .unwrap()
                .and_then(|s| s.active_attempt_id),
            Some(old_id)
        );

        // Now live trial crosses promotion threshold -> promotes cleanly!
        backend
            .torrents
            .lock()
            .unwrap()
            .get_mut("live_trial_hash_w26")
            .unwrap()
            .downloaded_bytes = 10 * 1024 * 1024;
        let rep2 = orch
            .poll_pt_attempts(&backend, now + ChronoDuration::seconds(30))
            .await
            .unwrap();
        assert_eq!(rep2.trial_promoted, 1);

        let trial_after_2 = store
            .get_subscription_attempt(trial_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(trial_after_2.status, "active");
        let old_after_2 = store
            .get_subscription_attempt(old_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old_after_2.status, "superseded");
        let u1_after_2 = store.get_wanted_item(u1_id).await.unwrap().unwrap();
        assert_eq!(u1_after_2.status, "grabbed");
        assert_eq!(u1_after_2.active_info_hash, "live_trial_hash_w26");
        assert_eq!(
            load_wanted_selection_state(&store, u1_id)
                .await
                .unwrap()
                .and_then(|s| s.active_attempt_id),
            Some(trial_id)
        );

        // Stale fail_and_release_attempt for old_id must NOT wipe wanted unit owned by trial_id
        // (both in "grabbed" and in "organizing" states).
        let mut stale_old = old_after_2.clone();
        orch.fail_and_release_attempt(&mut stale_old, &[u1_id], "stale failure", false, now)
            .await
            .unwrap();
        let u1_after_stale_grabbed = store.get_wanted_item(u1_id).await.unwrap().unwrap();
        assert_eq!(
            u1_after_stale_grabbed.status, "grabbed",
            "stale attempt failure must not reset grabbed unit owned by newer attempt"
        );
        assert_eq!(
            u1_after_stale_grabbed.active_info_hash,
            "live_trial_hash_w26"
        );
        assert_eq!(
            load_wanted_selection_state(&store, u1_id)
                .await
                .unwrap()
                .and_then(|s| s.active_attempt_id),
            Some(trial_id)
        );

        let mut u1_org = u1_after_stale_grabbed;
        u1_org.status = "organizing".into();
        store.upsert_wanted_item(&u1_org).await.unwrap();
        save_wanted_selection_state(
            &store,
            u1_id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(trial_id),
                pipeline_job_id: Some(777),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        orch.fail_and_release_attempt(&mut stale_old, &[u1_id], "stale failure org", false, now)
            .await
            .unwrap();
        let u1_after_stale_org = store.get_wanted_item(u1_id).await.unwrap().unwrap();
        assert_eq!(
            u1_after_stale_org.status, "organizing",
            "stale attempt failure must not reset organizing unit owned by newer attempt"
        );
        let sel_after_stale_org = load_wanted_selection_state(&store, u1_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel_after_stale_org.active_attempt_id, Some(trial_id));
        assert_eq!(sel_after_stale_org.pipeline_job_id, Some(777));
    }

    #[tokio::test]
    async fn wave27_wash_parallel_trial_rejects_downgrade_and_syncs_upgrade_target_quality() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95427,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Wash Trial Show".into(),
                original_title: "Wash Trial Show".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        struct WashTrialBackend {
            submitted: Mutex<Vec<String>>,
            deleted: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl PtDeliveryBackend for WashTrialBackend {
            async fn get_torrent(
                &self,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(None)
            }
            async fn add_trial_torrent(
                &self,
                _: &str,
                candidate: &ResourceCandidateRow,
                _: &[i64],
                _: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.submitted
                    .lock()
                    .unwrap()
                    .push(candidate.fingerprint.clone());
                Ok(TrialTorrentSubmitResult {
                    info_hash: candidate.info_hash.clone(),
                    already_exists: false,
                })
            }
            async fn delete_tasks(&self, _: &str, hashes: &[String], _: bool) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _: &str,
                _: &str,
            ) -> Result<LandingCheckResult> {
                unreachable!()
            }
            async fn stage_and_upload(
                &self,
                _: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                unreachable!()
            }
        }

        // Case 1: Smart mode wash from 1080p WEB-DL -> 2160p; 1080p downgrade candidate MUST be skipped,
        // 2160p REMUX upgrade candidate MUST be selected, and promote_trial_attempt MUST sync
        // `upgrade_target_quality` from the old 2160p WEB-DL target to 2160p REMUX.
        let sub_smart_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_smart = store.get_subscription(sub_smart_id).await.unwrap().unwrap();

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_smart_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2024-01-01".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: "/tv/Wash Trial Show/S01E01.1080p.WEB-DL.mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: "stalled_4k_webdl_smart".into(),
                emby_synced: false,
                grabbed_at: Some(now.to_rfc3339()),
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let u1_id = store.list_wanted_items(sub_smart_id).await.unwrap()[0].id;

        let old_smart_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_smart_id,
                candidate_fingerprint: "fp-orig-4k-webdl-smart".into(),
                units_json: serde_json::to_string(&vec![u1_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "stalled_4k_webdl_smart".into(),
                status: "active".into(),
                created_at: (now - ChronoDuration::minutes(30)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let from_1080_webdl = QualitySnapshot {
            version: 1,
            resolution: "1080p".into(),
            source_tier: "web-dl".into(),
            subtitle_languages: vec!["zh".into()],
            ..Default::default()
        };
        let stale_target_2160_webdl = QualitySnapshot {
            version: 1,
            resolution: "2160p".into(),
            source_tier: "web-dl".into(),
            subtitle_languages: vec!["zh".into()],
            ..Default::default()
        };
        save_wanted_selection_state(
            &store,
            u1_id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115-main".into(),
                upgrade_from_file_path: "/tv/Wash Trial Show/S01E01.1080p.WEB-DL.mkv".into(),
                upgrade_from_quality: Some(from_1080_webdl.clone()),
                upgrade_target_quality: Some(stale_target_2160_webdl),
                active_attempt_id: Some(old_smart_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // Only a 1080p WEB-DL candidate (same quality as baseline) exists initially -> MUST NOT start trial!
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-downgrade-1080p-w27".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wash.Trial.Show.S01E01.2024.1080p.WEB-DL.H264.中字".into(),
                download_url: "https://pt.example/download.php?id=2701&passkey=abc".into(),
                tmdb_id: 95427,
                info_hash: "hash_1080p_downgrade_w27".into(),
                size_bytes: 2_000_000_000,
                seeders: Some(80),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let backend = WashTrialBackend {
            submitted: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
        };
        let mut old_smart = store
            .get_subscription_attempt(old_smart_id)
            .await
            .unwrap()
            .unwrap();
        let started_with_only_1080p = orch
            .start_parallel_trial_replacement(&mut old_smart, &sub_smart, &backend, now)
            .await
            .unwrap();
        assert!(
            !started_with_only_1080p,
            "smart wash trial must reject 1080p candidate that does not upgrade 1080p WEB-DL baseline"
        );
        assert!(backend.submitted.lock().unwrap().is_empty());

        // Now add a 2160p REMUX upgrade candidate -> MUST be selected!
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-upgrade-2160p-remux-w27".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wash.Trial.Show.S01E01.2024.2160p.REMUX.HEVC.HDR10.中字".into(),
                download_url: "https://pt.example/download.php?id=2702&passkey=abc".into(),
                tmdb_id: 95427,
                info_hash: "hash_2160p_remux_w27".into(),
                size_bytes: 18_000_000_000,
                seeders: Some(30),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let started_with_4k = orch
            .start_parallel_trial_replacement(&mut old_smart, &sub_smart, &backend, now)
            .await
            .unwrap();
        assert!(started_with_4k);
        assert_eq!(
            *backend.submitted.lock().unwrap(),
            vec!["fp-upgrade-2160p-remux-w27".to_owned()]
        );

        let attempts = store
            .list_subscription_attempts(sub_smart_id, 20)
            .await
            .unwrap();
        let mut trial_smart = attempts
            .into_iter()
            .find(|a| a.replaced_attempt_id == Some(old_smart_id))
            .expect("trial attempt must exist");
        assert_eq!(trial_smart.status, "trial");

        // Promote trial -> `sel.upgrade_target_quality` MUST sync to 2160p REMUX.
        let promoted_task = PtTorrentStatus {
            info_hash: trial_smart.info_hash.clone(),
            state: "downloading".into(),
            downloaded_bytes: 12 * 1024 * 1024,
            download_speed: 2 * 1024 * 1024,
            save_path: "/downloads/tv".into(),
            ..Default::default()
        };
        let promoted = orch
            .promote_trial_attempt(&mut trial_smart, &promoted_task, &backend)
            .await
            .unwrap();
        assert!(promoted);

        let sel_after = load_wanted_selection_state(&store, u1_id)
            .await
            .unwrap()
            .expect("selection state must exist after promotion");
        assert_eq!(sel_after.active_attempt_id, Some(trial_smart.id));
        assert!(sel_after.upgrade_pending);
        let synced_target = sel_after
            .upgrade_target_quality
            .expect("upgrade_target_quality must be synced on promotion");
        assert_eq!(synced_target.resolution, "2160p");
        assert_eq!(synced_target.source_tier, "remux");
        assert_eq!(
            *backend.deleted.lock().unwrap(),
            vec!["stalled_4k_webdl_smart".to_owned()]
        );

        // Case 2: Rule mode wash with rule set allowing both ["2160p", "1080p"];
        // 1080p candidate passes rule hard-filter but MUST fail `is_rule_upgrade` against 1080p WEB-DL,
        // while 2160p Blu-ray candidate passes and syncs `upgrade_target_quality` even when trial
        // `quality_json` is empty (fallback via `candidate_id`).
        let rs_id = store
            .save_subscription_rule_set(&hexgate_db::SubscriptionRuleSetRow {
                id: 0,
                name: "Wave27 4K Upgrade Rule".into(),
                is_default: false,
                priority: 100,
                match_rules_json: r#"{"kinds":["tv"]}"#.into(),
                spec_json: r#"{"resolutions":["2160p","1080p"],"source_tiers":["remux","blu-ray","web-dl"]}"#.into(),
                upgrade_enabled: true,
                upgrade_ladder_json: r#"["resolution","source"]"#.into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let media_rule_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95428,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Wash Trial Show Rule".into(),
                original_title: "Wash Trial Show Rule".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_rule_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_rule_id,
                status: "active".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_rule = store.get_subscription(sub_rule_id).await.unwrap().unwrap();

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_rule_id,
                media_item_id: media_rule_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 2,
                in_scope: true,
                air_date: "2024-01-08".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: "/tv/Wash Trial Show Rule/S01E02.1080p.WEB-DL.mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: "stalled_4k_rule".into(),
                emby_synced: false,
                grabbed_at: Some(now.to_rfc3339()),
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let u2_id = store.list_wanted_items(sub_rule_id).await.unwrap()[0].id;
        let old_rule_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_rule_id,
                candidate_fingerprint: "fp-orig-4k-rule".into(),
                units_json: serde_json::to_string(&vec![u2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "stalled_4k_rule".into(),
                status: "active".into(),
                created_at: (now - ChronoDuration::minutes(30)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();
        save_wanted_selection_state(
            &store,
            u2_id,
            Some(&WantedSelectionState {
                phase: "upgrading".into(),
                upgrade_pending: true,
                upgrade_from_storage_id: "115-main".into(),
                upgrade_from_file_path: "/tv/Wash Trial Show Rule/S01E02.1080p.WEB-DL.mkv".into(),
                upgrade_from_quality: Some(from_1080_webdl),
                upgrade_target_quality: Some(QualitySnapshot {
                    version: 1,
                    resolution: "2160p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                active_attempt_id: Some(old_rule_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-rule-1080p-e2".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wash.Trial.Show.Rule.S01E02.2024.1080p.WEB-DL.H264.中字".into(),
                download_url: "https://pt.example/download.php?id=2703&passkey=abc".into(),
                tmdb_id: 95428,
                info_hash: "hash_rule_1080p_e2".into(),
                size_bytes: 2_000_000_000,
                seeders: Some(90),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let backend_rule = WashTrialBackend {
            submitted: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
        };
        let mut old_rule = store
            .get_subscription_attempt(old_rule_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !orch
                .start_parallel_trial_replacement(&mut old_rule, &sub_rule, &backend_rule, now)
                .await
                .unwrap(),
            "rule mode wash trial must reject 1080p candidate that fails is_rule_upgrade"
        );

        let bluray_cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-rule-2160p-bluray-e2".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Wash.Trial.Show.Rule.S01E02.2024.2160p.BluRay.HEVC.中字".into(),
                download_url: "https://pt.example/download.php?id=2704&passkey=abc".into(),
                tmdb_id: 95428,
                info_hash: "hash_rule_2160p_bluray_e2".into(),
                size_bytes: 16_000_000_000,
                seeders: Some(25),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            orch.start_parallel_trial_replacement(&mut old_rule, &sub_rule, &backend_rule, now)
                .await
                .unwrap()
        );
        assert_eq!(
            *backend_rule.submitted.lock().unwrap(),
            vec!["fp-rule-2160p-bluray-e2".to_owned()]
        );

        let mut trial_rule = store
            .list_subscription_attempts(sub_rule_id, 20)
            .await
            .unwrap()
            .into_iter()
            .find(|a| a.replaced_attempt_id == Some(old_rule_id))
            .expect("rule trial attempt must exist");
        assert_eq!(trial_rule.candidate_id, Some(bluray_cand.id));
        // Clear quality_json to verify promote_trial_attempt fallback via candidate_id.
        trial_rule.quality_json = "{}".into();
        store.save_subscription_attempt(&trial_rule).await.unwrap();

        let trial_rule_hash = trial_rule.info_hash.clone();
        let promoted_rule = orch
            .promote_trial_attempt(
                &mut trial_rule,
                &PtTorrentStatus {
                    info_hash: trial_rule_hash,
                    state: "downloading".into(),
                    downloaded_bytes: 10 * 1024 * 1024,
                    download_speed: 1024 * 1024,
                    save_path: "/downloads/tv".into(),
                    ..Default::default()
                },
                &backend_rule,
            )
            .await
            .unwrap();
        assert!(promoted_rule);

        let sel_rule_after = load_wanted_selection_state(&store, u2_id)
            .await
            .unwrap()
            .expect("rule selection state must exist");
        let synced_rule_target = sel_rule_after
            .upgrade_target_quality
            .expect("rule upgrade_target_quality must sync via candidate_id fallback");
        assert_eq!(synced_rule_target.resolution, "2160p");
        assert_eq!(synced_rule_target.source_tier, "blu-ray");
    }

    #[tokio::test]
    async fn wave27_parallel_trial_skips_partial_season_pack_and_picks_full_coverage_candidate() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95428,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Multi Ep Pack Show".into(),
                original_title: "Multi Ep Pack Show".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-02-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub = store.get_subscription(sub_id).await.unwrap().unwrap();

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2024-02-01".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115-main".into(),
                active_info_hash: "orig_stalled_multi_w27".into(),
                emby_synced: false,
                grabbed_at: Some(now.to_rfc3339()),
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 2,
                in_scope: true,
                air_date: "2024-02-08".into(),
                status: "grabbed".into(),
                search_attempts: 1,
                current_file_path: String::new(),
                current_storage_id: "115-main".into(),
                active_info_hash: "orig_stalled_multi_w27".into(),
                emby_synced: false,
                grabbed_at: Some(now.to_rfc3339()),
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted_items = store.list_wanted_items(sub_id).await.unwrap();
        let u1_id = wanted_items
            .iter()
            .find(|w| w.episode_number == 1)
            .unwrap()
            .id;
        let u2_id = wanted_items
            .iter()
            .find(|w| w.episode_number == 2)
            .unwrap()
            .id;

        // Candidate 1 (higher score: 2160p REMUX) — pre-submit file list ONLY has E01 (missing E02!)
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-partial-pre-2160p".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Multi.Ep.Pack.Show.S01.Complete.2024.2160p.REMUX.HEVC.中字".into(),
                download_url: "https://pt.example/download.php?id=2801&passkey=abc".into(),
                tmdb_id: 95428,
                info_hash: "hash_partial_pre_2160p".into(),
                size_bytes: 20_000_000_000,
                seeders: Some(120),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        // Candidate 2 (second highest score: 2160p WEB-DL) — pre-submit empty, live metadata ONLY has E01!
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-partial-live-2160p".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Multi.Ep.Pack.Show.S01.Complete.2024.2160p.WEB-DL.HEVC.中字".into(),
                download_url: "https://pt.example/download.php?id=2802&passkey=abc".into(),
                tmdb_id: 95428,
                info_hash: "hash_partial_live_2160p".into(),
                size_bytes: 12_000_000_000,
                seeders: Some(80),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        // Candidate 3 (1080p WEB-DL) — full coverage of [E01, E02] (plus E03 unselected)
        store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-full-1080p".into(),
                source_instance_id: "pt-1".into(),
                source_kind: "pt".into(),
                provider: "pt".into(),
                title: "Multi.Ep.Pack.Show.S01.Complete.2024.1080p.WEB-DL.H264.中字".into(),
                download_url: "https://pt.example/download.php?id=2803&passkey=abc".into(),
                tmdb_id: 95428,
                info_hash: "hash_full_1080p".into(),
                size_bytes: 6_000_000_000,
                seeders: Some(40),
                hit_and_run: Some(false),
                observed_at: now.to_rfc3339(),
                last_seen_at: now.to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        let old_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-orig-multi-w27".into(),
                units_json: serde_json::to_string(&vec![u1_id, u2_id]).unwrap(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                downloader_id: "qb".into(),
                info_hash: "orig_stalled_multi_w27".into(),
                status: "active".into(),
                created_at: (now - ChronoDuration::minutes(35)).to_rfc3339(),
                ..Default::default()
            })
            .await
            .unwrap();

        struct PartialPackTrialBackend {
            pre_files_by_fp: HashMap<String, Vec<PtTorrentFile>>,
            live_files_by_hash: HashMap<String, Vec<PtTorrentFile>>,
            submitted: Mutex<Vec<(String, Vec<i64>)>>,
            deleted: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl PtDeliveryBackend for PartialPackTrialBackend {
            async fn inspect_trial_torrent_files(
                &self,
                _: &str,
                candidate: &ResourceCandidateRow,
            ) -> Result<Vec<PtTorrentFile>> {
                Ok(self
                    .pre_files_by_fp
                    .get(&candidate.fingerprint)
                    .cloned()
                    .unwrap_or_default())
            }
            async fn get_torrent(
                &self,
                _: &str,
                info_hash: &str,
                _: bool,
            ) -> Result<Option<PtTorrentStatus>> {
                Ok(self
                    .live_files_by_hash
                    .get(info_hash)
                    .map(|files| PtTorrentStatus {
                        info_hash: info_hash.to_owned(),
                        state: "downloading".into(),
                        files: files.clone(),
                        ..Default::default()
                    }))
            }
            async fn add_trial_torrent(
                &self,
                _: &str,
                candidate: &ResourceCandidateRow,
                selected_files: &[i64],
                _: usize,
            ) -> Result<TrialTorrentSubmitResult> {
                self.submitted
                    .lock()
                    .unwrap()
                    .push((candidate.fingerprint.clone(), selected_files.to_vec()));
                Ok(TrialTorrentSubmitResult {
                    info_hash: candidate.info_hash.clone(),
                    already_exists: false,
                })
            }
            async fn delete_tasks(&self, _: &str, hashes: &[String], _: bool) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn check_local_landing_dir(
                &self,
                _: &str,
                _: &str,
            ) -> Result<LandingCheckResult> {
                unreachable!()
            }
            async fn stage_and_upload(
                &self,
                _: &PtStageUploadRequest,
            ) -> Result<PtStageUploadOutcome> {
                unreachable!()
            }
        }

        let mut pre_files_by_fp = HashMap::new();
        pre_files_by_fp.insert(
            "fp-partial-pre-2160p".into(),
            vec![PtTorrentFile {
                index: 0,
                name: "Multi.Ep.Pack.Show.S01E01.2160p.mkv".into(),
                size: 5_000_000_000,
                ..Default::default()
            }],
        );
        pre_files_by_fp.insert(
            "fp-full-1080p".into(),
            vec![
                PtTorrentFile {
                    index: 0,
                    name: "Multi.Ep.Pack.Show.S01E01.1080p.mkv".into(),
                    size: 1_500_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 1,
                    name: "Multi.Ep.Pack.Show.S01E02.1080p.mkv".into(),
                    size: 1_500_000_000,
                    ..Default::default()
                },
                PtTorrentFile {
                    index: 2,
                    name: "Multi.Ep.Pack.Show.S01E03.1080p.mkv".into(),
                    size: 1_500_000_000,
                    ..Default::default()
                },
            ],
        );

        let mut live_files_by_hash = HashMap::new();
        live_files_by_hash.insert(
            "hash_partial_live_2160p".into(),
            vec![PtTorrentFile {
                index: 0,
                name: "Multi.Ep.Pack.Show.S01E01.2160p.WEB-DL.mkv".into(),
                size: 3_000_000_000,
                ..Default::default()
            }],
        );

        let backend = PartialPackTrialBackend {
            pre_files_by_fp,
            live_files_by_hash,
            submitted: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
        };

        let mut old_att = store
            .get_subscription_attempt(old_att_id)
            .await
            .unwrap()
            .unwrap();
        let started = orch
            .start_parallel_trial_replacement(&mut old_att, &sub, &backend, now)
            .await
            .unwrap();
        assert!(started);

        // Pre-submit partial pack was never submitted; live partial pack was submitted then deleted;
        // full-coverage pack was submitted with exact [0, 1] selection for [E01, E02].
        assert_eq!(
            *backend.submitted.lock().unwrap(),
            vec![
                ("fp-partial-live-2160p".into(), vec![]),
                ("fp-full-1080p".into(), vec![0, 1]),
            ]
        );
        assert_eq!(
            *backend.deleted.lock().unwrap(),
            vec!["hash_partial_live_2160p".to_owned()]
        );

        let trial = store
            .list_subscription_attempts(sub_id, 20)
            .await
            .unwrap()
            .into_iter()
            .find(|a| a.replaced_attempt_id == Some(old_att_id))
            .expect("full-coverage trial attempt must be created");
        assert_eq!(trial.candidate_fingerprint, "fp-full-1080p");
        assert_eq!(trial.selected_files_json, "[0,1]");

        let (acts, _) = store
            .list_subscription_activities(sub_id, 20, 0)
            .await
            .unwrap();
        let mismatch_count = acts
            .iter()
            .filter(|a| a.event_type == "pt_file_mismatch")
            .count();
        assert!(
            mismatch_count >= 2,
            "both pre-submit and live partial packs must emit pt_file_mismatch activities"
        );
    }

    #[tokio::test]
    async fn downloader_audit_pt_completion_cross_attempt_guard_and_landing_recovery() {
        // 1. PtTorrentStatus::is_completed() must reject checking/error/downloading even at 1.0 progress
        let checking_task = PtTorrentStatus {
            info_hash: "h1".into(),
            state: "checking".into(),
            progress: 1.0,
            ..Default::default()
        };
        assert!(!checking_task.is_completed());
        let error_task = PtTorrentStatus {
            info_hash: "h2".into(),
            state: "error".into(),
            progress: 1.0,
            ..Default::default()
        };
        assert!(!error_task.is_completed());
        let seeding_task = PtTorrentStatus {
            info_hash: "h3".into(),
            state: "seeding".into(),
            progress: 1.0,
            ..Default::default()
        };
        assert!(seeding_task.is_completed());

        // 2. Cross-attempt live share guard prevents deleting a shared info_hash while another
        //    attempt in the same downloader is still active/trial/uploading.
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 991001,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Shared Pack Show".into(),
                original_title: "Shared Pack Show".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-01-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-1".into(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let att1_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-1".into(),
                info_hash: "shared_hash_001".into(),
                status: "cleanup_pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let _att2_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                downloader_id: "qb-1".into(),
                info_hash: "SHARED_HASH_001".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let att1 = store
            .get_subscription_attempt(att1_id)
            .await
            .unwrap()
            .unwrap();
        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let (can_del, reason) = orch.can_safely_delete_torrent(&att1, None).await.unwrap();
        assert!(!can_del, "shared live info_hash must not be deleted");
        assert!(
            reason.contains("共享同一 info_hash"),
            "unexpected retain reason: {reason}"
        );

        // 3. Landing brake notice auto-resolves once directory becomes readable again.
        let landing = LandingCheckResult {
            readable: false,
            local_dir: "/downloads/tv".into(),
            reason: "目录不可读".into(),
        };
        orch.record_landing_brake_notice(&att1, &landing)
            .await
            .unwrap();
        let active_before = store
            .list_active_subscription_notices(Some("landing_brake"))
            .await
            .unwrap();
        assert_eq!(active_before.len(), 1);
        orch.resolve_landing_brake_notice(
            &att1,
            &LandingCheckResult {
                readable: true,
                local_dir: "/downloads/tv".into(),
                reason: String::new(),
            },
        )
        .await
        .unwrap();
        let active_after = store
            .list_active_subscription_notices(Some("landing_brake"))
            .await
            .unwrap();
        assert!(active_after.is_empty());

        // 4. PT upload retry cap constant is 12 (aligned with Go).
        assert_eq!(DEFAULT_MAX_PT_UPLOAD_RETRIES, 12);
    }

    #[tokio::test]
    async fn snapshot_missing_wash_rollback_preserves_candidate_without_blacklisting() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 99301,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "One Battle After Another".into(),
                original_title: "One Battle After Another".into(),
                year: 2025,
                status: "Released".into(),
                release_date: "2025-09-26".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2025-09-26".into(),
                status: "organizing".into(),
                search_attempts: 0,
                current_storage_id: "115".into(),
                current_file_path: "/Movies/OneBattle.1080p.mkv".into(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted_id = store.list_wanted_items(sub_id).await.unwrap()[0].id;
        let att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-4k-wash-healthy".into(),
                units_json: format!("[{wanted_id}]"),
                delivery_method: "cloud_share".into(),
                info_hash: "share:sw337c3435t".into(),
                target_storage_id: "115".into(),
                pipeline_job_id: Some(7701),
                status: "needs_review".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        save_wanted_selection_state(
            &store,
            wanted_id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(att_id),
                pipeline_job_id: Some(7701),
                upgrade_pending: true,
                upgrade_from_storage_id: "115".into(),
                upgrade_from_file_path: "/Movies/OneBattle.1080p.mkv".into(),
                upgrade_from_quality: Some(QualitySnapshot {
                    resolution: "1080p".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let mut insps = HashMap::new();
        insps.insert(
            7701,
            PipelineJobInspection {
                status: "needs_review".into(),
                used_organizer: true,
                organized_files: Vec::new(),
                error_code: "SNAPSHOT_MISSING".into(),
                error_message: "转存完成但未能记录资源快照，已阻止自动整理".into(),
            },
        );
        let wash_backend = MockWashBackend {
            inspections: Mutex::new(insps),
            fail_enqueue: false,
            enqueued: Mutex::new(Vec::new()),
        };

        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let rep = orch
            .poll_organizing_wanted(&wash_backend, now)
            .await
            .unwrap();
        assert_eq!(rep.wash_reverted, 1);

        let w_after = store.get_wanted_item(wanted_id).await.unwrap().unwrap();
        assert_eq!(w_after.status, "fulfilled");
        assert_eq!(w_after.current_file_path, "/Movies/OneBattle.1080p.mkv");

        let att_after = store
            .get_subscription_attempt(att_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !att_after.blacklisted,
            "SNAPSHOT_MISSING internal fault must NOT permanently blacklist a healthy 4K candidate"
        );
        assert_eq!(att_after.status, "needs_review");

        let share_cache = ShareCacheManager::new(store.clone());
        assert!(
            share_cache
                .is_share_skipped_for_units(sub_id, "sw337c3435t", &["movie".to_owned()])
                .await
                .unwrap(),
            "temporary cooldown skip should be recorded to prevent immediate re-transfer loops"
        );
    }
}
