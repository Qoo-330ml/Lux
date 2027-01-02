//! Subscription engine: lifecycle, Go-aligned `apply_episode_floor` & `apply_episode_cap`,
//! 3-source gap reconciliation (`emby_shadow_episodes` + `organizer_records` + Emby movie library),
//! `active <-> completed` status state machine, and L1-identity-guarded dispatch planning.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use hexgate_core::host_bridges::HostWatchActivity;
use hexgate_core::{HexError, Result};
use hexgate_db::{
    EmbyShadowEpisodeRow, MediaItemRow, MediaSeasonRow, OrganizerRecordQuery, Store,
    SubscriptionActivityRow, SubscriptionRow, SubscriptionWantedItemRow,
};
use hexgate_organizer::{TmdbMatch, TmdbSubscriptionDetails};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::identity::{
    CandidateIdentityInput, IdentityTwin, MediaIdentity, match_candidate_to_pending_units,
    match_prepared_identity, parse_candidate, prepare_media_identity,
};
use crate::orchestrator::{
    DeliveryCapabilities, DeliveryRoute, ResourceLinkKind, classify_resource_link,
    effective_delivery_order, episode_claim_scope_key, is_locked_dian115_reference,
    load_wanted_selection_states_batch, normalize_storage_provider, route_candidate_input,
    save_wanted_selection_state,
};
use crate::ruleset::{
    QualitySnapshot, evaluate_rule_set_for_media, is_rule_upgrade, load_rule_set_by_id,
    rule_upgrade_cutoff_reached, snapshot_from_parsed,
};
use crate::schedules::{DEFAULT_MOVIE_GRACE_DAYS, sync_schedule_obligations};
use crate::scorer::{CandidateInput, QualityPreference, ScoredCandidate, score_candidate};
use crate::shares::{extract_115_share_code, has_active_part_followup_window, wanted_unit_keys};
use crate::smart::{
    ReleaseFact, SmartPolicy, SmartWaitAction, WantedSelectionState, estimate_import_lead_time,
    evaluate_smart_wait_decision, is_smart_upgrade, load_smart_memory, quality_vector,
    season_locked_series_key, series_key, smart_eligible, watchable,
};
use crate::upgrade::{WashTargetInfo, build_wash_target_info, evaluate_upgrade};

pub const MAX_EPISODE_FLOOR: i64 = 2000;
const SUB_META_USER_KEY: &str = "__subscription_meta__";
const EMBY_SHADOW_MOVIE_IMDB_USER_KEY: &str = "__emby_shadow_movie_imdb__";

/// Reorders subscriptions using host watch-state telemetry (ADR-056 Phase 5):
/// - Tier 0 (highest): actively watched within the last 30 days and not yet fully watched.
/// - Tier 1: has watch history or active watchers, or has not started yet.
/// - Tier 2 (lowest): already fully watched (`all_watched == true`) and no recent activity.
///
/// Ties preserve the original relative order (stable sort).
pub fn prioritize_subscriptions_by_watch_activity(
    subs: &mut [SubscriptionRow],
    tmdb_by_media_item: &HashMap<i64, i64>,
    activity_by_tmdb: &HashMap<i64, HostWatchActivity>,
    now_unix: i64,
) {
    const RECENT_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;
    subs.sort_by_key(|sub| {
        let Some(&tmdb_id) = tmdb_by_media_item.get(&sub.media_item_id) else {
            return (1_u8, i64::MAX);
        };
        let Some(act) = activity_by_tmdb.get(&tmdb_id) else {
            return (1_u8, i64::MAX);
        };
        let recent = act
            .last_played_at
            .is_some_and(|ts| now_unix.saturating_sub(ts) <= RECENT_WINDOW_SECS);
        let tier = if (recent || act.active_watchers > 0) && !act.all_watched {
            0_u8
        } else if act.all_watched && !recent {
            2_u8
        } else {
            1_u8
        };
        let recency_key = act.last_played_at.map(|ts| -ts).unwrap_or(i64::MAX);
        (tier, recency_key)
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeGap {
    pub subscription_id: i64,
    pub media_item_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscriptionDispatchReport {
    pub subscription_id: i64,
    pub gaps_found: usize,
    pub claimed_episodes: Vec<(i64, i64)>,
    pub skipped_already_claimed: usize,
    pub best_candidates: Vec<ScoredCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Optional per-season episode tracking window `[start, end]` (`end = None` means open-ended).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeCap {
    pub start: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
}

impl EpisodeCap {
    pub fn covers(&self, ep: i64) -> bool {
        let start = if self.start <= 0 { 1 } else { self.start };
        if ep < start {
            return false;
        }
        if let Some(end) = self.end
            && ep > end
        {
            return false;
        }
        true
    }
}

/// Observed episode count evidence exceeding TMDB metadata (e.g. domestic dramas).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeEvidence {
    #[serde(default)]
    pub site_episode: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub site_title: String,
    #[serde(default)]
    pub douban_count: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dismissed_at: String,
    #[serde(default)]
    pub dismissed_max: i64,
}

/// Un-dismissed user prompt indicating a season has more episodes than TMDB knows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeHint {
    pub season_number: i64,
    pub known_count: i64,
    pub floor: i64,
    pub suggested: i64,
    pub site_episode: i64,
    pub site_title: String,
    pub douban_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodeSchedule {
    #[serde(default)]
    pub number: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub air_date: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedUnit {
    pub season_number: i64,
    pub episode_number: i64,
    pub air_date: String,
    pub is_placeholder: bool,
}

/// Extended L1 identity metadata persisted for a `MediaItemRow` / subscription.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaIdentityMeta {
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub original_title: String,
    #[serde(default)]
    pub year: i32,
    #[serde(default)]
    pub original_language: String,
    #[serde(default)]
    pub origin_countries: Vec<String>,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub identity_twins: Vec<IdentityTwin>,
}

fn dedup_non_empty_strings<I: IntoIterator<Item = String>>(items: I) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in items {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

impl MediaIdentityMeta {
    /// Build a complete L1 identity metadata record directly from TMDB movie/TV subscription details.
    pub fn from_tmdb_subscription_details(details: &TmdbSubscriptionDetails) -> Self {
        let mut all_aliases = Vec::with_capacity(details.aliases.len() + 2);
        if !details.title.trim().is_empty() {
            all_aliases.push(details.title.clone());
        }
        if !details.original_title.trim().is_empty() {
            all_aliases.push(details.original_title.clone());
        }
        all_aliases.extend(details.aliases.iter().cloned());
        Self {
            tmdb_id: details.tmdb_id,
            imdb_id: details.imdb_id.trim().to_owned(),
            title: details.title.trim().to_owned(),
            original_title: details.original_title.trim().to_owned(),
            year: details.year.unwrap_or(0),
            original_language: details.original_language.trim().to_owned(),
            origin_countries: dedup_non_empty_strings(details.origin_countries.clone()),
            genre_ids: details.genre_ids.clone(),
            aliases: dedup_non_empty_strings(all_aliases),
            identity_twins: Vec::new(),
        }
    }

    /// Build a L1 identity metadata record from a [`TmdbMatch`] and optional extra aliases.
    pub fn from_tmdb_match(m: &TmdbMatch, extra_aliases: &[String]) -> Self {
        let mut all_aliases = Vec::with_capacity(extra_aliases.len() + 2);
        if !m.title.trim().is_empty() {
            all_aliases.push(m.title.clone());
        }
        if !m.original_title.trim().is_empty() {
            all_aliases.push(m.original_title.clone());
        }
        all_aliases.extend(extra_aliases.iter().cloned());
        Self {
            tmdb_id: m.tmdb_id,
            imdb_id: m.imdb_id.trim().to_owned(),
            title: m.title.trim().to_owned(),
            original_title: m.original_title.trim().to_owned(),
            year: m.year.unwrap_or(0),
            original_language: m.original_language.trim().to_owned(),
            origin_countries: dedup_non_empty_strings(m.origin_country.clone()),
            genre_ids: m.genre_ids.clone(),
            aliases: dedup_non_empty_strings(all_aliases),
            identity_twins: Vec::new(),
        }
    }

    /// Build a L1 identity metadata record from explicit TMDB/IMDb fields and aliases.
    pub fn from_parts(
        tmdb_id: i64,
        imdb_id: impl Into<String>,
        title: impl Into<String>,
        original_title: impl Into<String>,
        year: Option<i32>,
        aliases: Vec<String>,
    ) -> Self {
        let title_s = title.into().trim().to_owned();
        let orig_s = original_title.into().trim().to_owned();
        let mut all_aliases = Vec::with_capacity(aliases.len() + 2);
        if !title_s.is_empty() {
            all_aliases.push(title_s.clone());
        }
        if !orig_s.is_empty() {
            all_aliases.push(orig_s.clone());
        }
        all_aliases.extend(aliases);
        Self {
            tmdb_id,
            imdb_id: imdb_id.into().trim().to_owned(),
            title: title_s,
            original_title: orig_s,
            year: year.unwrap_or(0),
            original_language: String::new(),
            origin_countries: Vec::new(),
            genre_ids: Vec::new(),
            aliases: dedup_non_empty_strings(all_aliases),
            identity_twins: Vec::new(),
        }
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.original_language = language.into().trim().to_owned();
        self
    }

    pub fn with_origin_countries(mut self, countries: Vec<String>) -> Self {
        self.origin_countries = dedup_non_empty_strings(countries);
        self
    }

    pub fn with_genre_ids(mut self, genre_ids: Vec<i32>) -> Self {
        self.genre_ids = genre_ids;
        self
    }

    pub fn with_identity_twins(mut self, twins: Vec<IdentityTwin>) -> Self {
        self.identity_twins = twins;
        self
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self)
            .map_err(|e| HexError::Other(format!("encode media identity meta: {e}")))
    }

    pub fn from_json(raw: &str) -> Self {
        if raw.trim().is_empty() {
            return Self::default();
        }
        serde_json::from_str(raw).unwrap_or_default()
    }
}

/// Extended per-subscription gap-tracking metadata (floors, caps, evidence).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscriptionGapMeta {
    #[serde(default)]
    pub episode_floors: BTreeMap<i64, i64>,
    #[serde(default)]
    pub episode_caps: BTreeMap<i64, EpisodeCap>,
    #[serde(default)]
    pub episode_evidence: BTreeMap<i64, EpisodeEvidence>,
}

/// Summary of one 3-source reconciliation pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub subscription_id: i64,
    pub total_in_scope: usize,
    pub fulfilled_count: usize,
    pub emby_fulfilled: usize,
    pub organizer_fulfilled: usize,
    pub missing_count: usize,
    pub previous_status: String,
    pub new_status: String,
    pub created_units: usize,
    pub updated_units: usize,
}

/// Optional Emby library / shadow existence lookup backend for 3-source reconciliation
/// covering BOTH movies (by TMDB/IMDb ID) and TV episodes (by TMDB ID + S/E).
#[async_trait]
pub trait EmbyLibraryLookup: Send + Sync {
    async fn movie_in_emby_library(&self, tmdb_id: i64) -> Result<bool>;

    /// Locate a movie in Emby by TMDB ID and/or IMDb ID, returning `Some(path)` if owned.
    async fn find_movie_in_emby(&self, tmdb_id: i64, _imdb_id: &str) -> Result<Option<String>> {
        if self.movie_in_emby_library(tmdb_id).await? {
            Ok(Some(String::new()))
        } else {
            Ok(None)
        }
    }

    /// Optional lookup returning `(season, episode) -> path` for a TV show in Emby.
    /// Returning `Ok(None)` delegates directly to `Store`'s `emby_shadow_episodes` table.
    async fn tv_episodes_in_emby(
        &self,
        _tmdb_id: i64,
    ) -> Result<Option<HashMap<(i64, i64), String>>> {
        Ok(None)
    }
}

/// Default no-op Emby movie lookup.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEmbyLibraryLookup;

#[async_trait]
impl EmbyLibraryLookup for NoopEmbyLibraryLookup {
    async fn movie_in_emby_library(&self, _tmdb_id: i64) -> Result<bool> {
        Ok(false)
    }
}

/// SQLite-backed Emby shadow lookup querying `emby_shadow_episodes` (and IMDb movie shadow index)
/// directly from `Store` for BOTH movies (by TMDB/IMDb ID) and TV episodes (by TMDB ID + S/E).
#[derive(Clone)]
pub struct StoreEmbyShadowLookup {
    store: Store,
}

impl StoreEmbyShadowLookup {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Record a movie present in Emby into the local SQLite shadow store (`season=0, episode=0`),
    /// indexing both `tmdb_id` and optional `imdb_id` so movie subscriptions dedupe offline.
    pub async fn record_movie_shadow(
        &self,
        item_id: &str,
        tmdb_id: i64,
        imdb_id: &str,
        title: &str,
        path: &str,
    ) -> Result<()> {
        let now_iso = Utc::now().to_rfc3339();
        if tmdb_id > 0 {
            self.store
                .upsert_emby_shadow_episodes_batch(&[EmbyShadowEpisodeRow {
                    id: 0,
                    item_id: item_id.trim().to_owned(),
                    series_id: imdb_id.trim().to_ascii_lowercase(),
                    series_name: title.trim().to_owned(),
                    tmdb_id,
                    season_number: 0,
                    episode_number: 0,
                    path: path.trim().to_owned(),
                    emby_date_created: Some(now_iso.clone()),
                    emby_date_last_saved: Some(now_iso.clone()),
                    seen_at: now_iso.clone(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso,
                }])
                .await?;
        }
        let imdb_norm = imdb_id.trim().to_ascii_lowercase();
        if !imdb_norm.is_empty() {
            let payload = serde_json::json!({
                "item_id": item_id.trim(),
                "tmdb_id": tmdb_id,
                "path": path.trim(),
            })
            .to_string();
            self.store
                .put_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, &imdb_norm, &payload)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl EmbyLibraryLookup for StoreEmbyShadowLookup {
    async fn movie_in_emby_library(&self, tmdb_id: i64) -> Result<bool> {
        Ok(self.find_movie_in_emby(tmdb_id, "").await?.is_some())
    }

    async fn find_movie_in_emby(&self, tmdb_id: i64, imdb_id: &str) -> Result<Option<String>> {
        if tmdb_id > 0 {
            let rows = self
                .store
                .list_emby_shadow_episodes_by_tmdb(tmdb_id, None)
                .await?;
            if let Some(movie_row) = rows
                .into_iter()
                .find(|r| r.season_number == 0 && r.episode_number == 0)
            {
                return Ok(Some(movie_row.path));
            }
        }
        let imdb_norm = imdb_id.trim().to_ascii_lowercase();
        if !imdb_norm.is_empty()
            && let Some(pref) = self
                .store
                .get_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, &imdb_norm)
                .await?
        {
            let path = serde_json::from_str::<serde_json::Value>(&pref.value_json)
                .ok()
                .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(str::to_owned))
                .unwrap_or_default();
            return Ok(Some(path));
        }
        Ok(None)
    }

    async fn tv_episodes_in_emby(
        &self,
        tmdb_id: i64,
    ) -> Result<Option<HashMap<(i64, i64), String>>> {
        if tmdb_id <= 0 {
            return Ok(Some(HashMap::new()));
        }
        let rows = self
            .store
            .list_emby_shadow_episodes_by_tmdb(tmdb_id, None)
            .await?;
        let mut map = HashMap::new();
        for ep in rows {
            if ep.episode_number > 0 {
                map.insert((ep.season_number, ep.episode_number), ep.path);
            }
        }
        Ok(Some(map))
    }
}

/// Evaluation options for [`SubscriptionEngine::evaluate_candidates_with_smart_and_upgrade`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CandidateEvalOptions {
    #[serde(default)]
    pub pref: QualityPreference,
    /// Optional explicit SmartPolicy override (defaults to `smart_subscription_memory.defaults`).
    #[serde(default)]
    pub smart_policy: Option<SmartPolicy>,
    /// Optional historical episode arrival facts for statistical `predict_release`.
    #[serde(default)]
    pub release_history: Vec<ReleaseFact>,
    /// Bypass smart waiting timers (e.g. manual "grab now").
    #[serde(default)]
    pub force_immediate: bool,
    /// Minimum score delta for legacy fallback upgrade checks.
    #[serde(default = "default_upgrade_min_delta")]
    pub upgrade_min_delta: i32,
    /// Optional score cutoff for legacy fallback upgrade checks.
    #[serde(default)]
    pub upgrade_cutoff_score: Option<i32>,
    /// Optional explicit clock override for deterministic tests.
    #[serde(default)]
    pub now: Option<DateTime<Utc>>,
    /// Optional explicit delivery channel order override (e.g. `["hexpool_rapid", "cloud_share", "cloud_offline", "pt_upload"]`).
    #[serde(default)]
    pub delivery_order: Vec<String>,
    /// Optional explicit delivery capabilities (resolved from concrete storage driver + downloaders).
    #[serde(default)]
    pub delivery_capabilities: Option<DeliveryCapabilities>,
    /// Optional explicit canonical storage provider override (e.g. `"115"` for custom-named 115 drivers).
    #[serde(default)]
    pub target_storage_provider: Option<String>,
}

fn default_upgrade_min_delta() -> i32 {
    15
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitEvalAction {
    Dispatch,
    UpgradeWash,
    Waiting,
    AwaitingSubtitles,
    NoMatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitCandidateDecision {
    pub wanted_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub action: UnitEvalAction,
    pub selected_candidate: Option<ScoredCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_candidates: Vec<ScoredCandidate>,
    pub target_quality: Option<QualitySnapshot>,
    pub locked_series_key: String,
    pub smart_state: Option<WantedSelectionState>,
    pub wash_target: Option<WashTargetInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_route: Option<DeliveryRoute>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CandidateEvalReport {
    pub subscription_id: i64,
    pub selection_mode: String,
    pub decisions: Vec<UnitCandidateDecision>,
    pub dispatch_count: usize,
    pub upgrade_wash_count: usize,
    pub waiting_count: usize,
    pub awaiting_subtitles_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_wait_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Expands `E = (selected_seasons ∩ EpisodeCap[s] ∪ EpisodeFloor[s])` for TV, or `(0, 0)` for movies.
pub fn compute_expected_units(
    media: &MediaItemRow,
    seasons: &[MediaSeasonRow],
    selected_seasons: &[i64],
    follow_future: bool,
    caps: &BTreeMap<i64, EpisodeCap>,
    floors: &BTreeMap<i64, i64>,
    today: DateTime<Utc>,
) -> Vec<ExpectedUnit> {
    if media.kind.eq_ignore_ascii_case("movie") {
        return vec![ExpectedUnit {
            season_number: 0,
            episode_number: 0,
            air_date: media.release_date.clone(),
            is_placeholder: false,
        }];
    }

    let mut season_map: HashMap<i64, &MediaSeasonRow> = HashMap::new();
    for sc in seasons {
        if sc.season_number >= 0 {
            season_map.insert(sc.season_number, sc);
        }
    }

    let mut target_seasons: HashSet<i64> = HashSet::new();
    for &sn in selected_seasons {
        if sn >= 0 {
            target_seasons.insert(sn);
        }
    }
    if follow_future {
        let today_str = today.format("%Y-%m-%d").to_string();
        for sc in seasons {
            if sc.season_number <= 0 {
                continue;
            }
            if !sc.air_date.is_empty() && sc.air_date >= today_str {
                target_seasons.insert(sc.season_number);
                continue;
            }
            for ep in parse_season_episodes(&sc.episodes_json) {
                if ep.air_date.is_empty() || ep.air_date >= today_str {
                    target_seasons.insert(sc.season_number);
                    break;
                }
            }
        }
    }
    for (&sn, &fl) in floors {
        if sn >= 0 && fl > 0 {
            target_seasons.insert(sn);
        }
    }
    if target_seasons.is_empty() && selected_seasons.is_empty() && !follow_future {
        for sc in seasons {
            if sc.season_number > 0 {
                target_seasons.insert(sc.season_number);
            }
        }
    }

    let mut sorted_seasons: Vec<i64> = target_seasons.into_iter().collect();
    sorted_seasons.sort_unstable();

    let mut units = Vec::new();
    for sn in sorted_seasons {
        let mut ep_map: HashMap<i64, EpisodeSchedule> = HashMap::new();
        let mut max_known = 0_i64;
        if let Some(sc) = season_map.get(&sn) {
            for ep in parse_season_episodes(&sc.episodes_json) {
                if ep.number > max_known {
                    max_known = ep.number;
                }
                ep_map.insert(ep.number, ep);
            }
            if sc.episode_count > max_known {
                max_known = sc.episode_count;
            }
        }
        if let Some(&fl) = floors.get(&sn) {
            let clamped = fl.min(MAX_EPISODE_FLOOR);
            if clamped > max_known {
                max_known = clamped;
            }
        }
        if max_known <= 0 {
            continue;
        }
        let cap_opt = caps.get(&sn);
        for ep_num in 1..=max_known {
            if let Some(cap) = cap_opt
                && !cap.covers(ep_num)
            {
                continue;
            }
            let known = ep_map.get(&ep_num);
            units.push(ExpectedUnit {
                season_number: sn,
                episode_number: ep_num,
                air_date: known.map(|e| e.air_date.clone()).unwrap_or_default(),
                is_placeholder: known.is_none(),
            });
        }
    }
    units
}

fn parse_season_episodes(raw: &str) -> Vec<EpisodeSchedule> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str(raw).unwrap_or_default()
}

fn is_ongoing_media_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "returning series" | "in production" | "planned"
    )
}

#[derive(Clone)]
pub struct SubscriptionEngine {
    store: Store,
    custom_emby_lookup: Arc<std::sync::RwLock<Option<Arc<dyn EmbyLibraryLookup>>>>,
}

impl SubscriptionEngine {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            custom_emby_lookup: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Installs an in-process library lookup backend (e.g. direct Lux `media_items` SQL lookup
    /// when Hexgate runs embedded inside Lux), superseding the SQLite `emby_shadow_episodes` table.
    pub fn set_emby_lookup(&self, lookup: Arc<dyn EmbyLibraryLookup>) {
        if let Ok(mut guard) = self.custom_emby_lookup.write() {
            *guard = Some(lookup);
        }
    }

    /// Returns the currently installed custom library lookup override, if any.
    pub fn custom_emby_lookup(&self) -> Option<Arc<dyn EmbyLibraryLookup>> {
        self.custom_emby_lookup
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Persist extended L1 identity metadata (aliases, genre_ids, origin_countries, language, twins)
    /// for a media item so `plan_dispatch` and reconciliation have full L1 matching precision.
    pub async fn save_media_identity_meta(
        &self,
        media_item_id: i64,
        meta: &MediaIdentityMeta,
    ) -> Result<()> {
        let json = serde_json::to_string(meta)
            .map_err(|e| HexError::Other(format!("encode media identity meta: {e}")))?;
        self.store
            .put_user_preference(
                SUB_META_USER_KEY,
                &format!("media:{media_item_id}:meta"),
                &json,
            )
            .await
    }

    pub async fn load_media_identity_meta(&self, media_item_id: i64) -> Result<MediaIdentityMeta> {
        let Some(row) = self
            .store
            .get_user_preference(SUB_META_USER_KEY, &format!("media:{media_item_id}:meta"))
            .await?
        else {
            return Ok(MediaIdentityMeta::default());
        };
        Ok(serde_json::from_str(&row.value_json).unwrap_or_default())
    }

    /// Persist L1 identity metadata keyed by `subscription_id` (resolving its `media_item_id`).
    pub async fn save_subscription_identity_meta(
        &self,
        subscription_id: i64,
        meta: &MediaIdentityMeta,
    ) -> Result<()> {
        let sub = self
            .store
            .get_subscription(subscription_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("subscription {subscription_id} not found"))
            })?;
        self.save_media_identity_meta(sub.media_item_id, meta).await
    }

    /// Load L1 identity metadata for a `subscription_id`.
    pub async fn load_subscription_identity_meta(
        &self,
        subscription_id: i64,
    ) -> Result<MediaIdentityMeta> {
        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(MediaIdentityMeta::default());
        };
        self.load_media_identity_meta(sub.media_item_id).await
    }

    pub async fn save_gap_meta(
        &self,
        subscription_id: i64,
        meta: &SubscriptionGapMeta,
    ) -> Result<()> {
        let json = serde_json::to_string(meta)
            .map_err(|e| HexError::Other(format!("encode subscription gap meta: {e}")))?;
        self.store
            .put_user_preference(
                SUB_META_USER_KEY,
                &format!("sub:{subscription_id}:gap_meta"),
                &json,
            )
            .await
    }

    pub async fn load_gap_meta(&self, subscription_id: i64) -> Result<SubscriptionGapMeta> {
        let Some(row) = self
            .store
            .get_user_preference(
                SUB_META_USER_KEY,
                &format!("sub:{subscription_id}:gap_meta"),
            )
            .await?
        else {
            return Ok(SubscriptionGapMeta::default());
        };
        Ok(serde_json::from_str(&row.value_json).unwrap_or_default())
    }

    /// Create or ensure a subscription + initial wanted units (movie = S0E0, tv = S{season}E1..=ep_count).
    pub async fn subscribe_media(
        &self,
        media: &MediaItemRow,
        seasons_episodes: &[(i64, i64)],
        target_storage_id: &str,
    ) -> Result<i64> {
        let media_id = self.store.upsert_media_item(media).await?;
        let sub_id = self
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: serde_json::to_string(
                    &seasons_episodes.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
                )
                .unwrap_or_else(|_| "[]".into()),
                follow_future: true,
                target_storage_id: target_storage_id.to_owned(),
                playback_storage_id: target_storage_id.to_owned(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await?;

        if media.kind == "movie" || seasons_episodes.is_empty() {
            self.store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: media.kind.clone(),
                    season_number: 0,
                    episode_number: 0,
                    in_scope: true,
                    air_date: media.release_date.clone(),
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
                .await?;
        } else {
            let season_rows: Vec<MediaSeasonRow> = seasons_episodes
                .iter()
                .map(|&(season, ep_count)| MediaSeasonRow {
                    id: 0,
                    media_item_id: media_id,
                    season_number: season,
                    name: format!("Season {season}"),
                    air_date: media.release_date.clone(),
                    episode_count: ep_count,
                    episodes_json: "[]".into(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .collect();
            let _ = self
                .store
                .upsert_media_seasons(media_id, &season_rows)
                .await;

            for &(season, ep_count) in seasons_episodes {
                for ep in 1..=ep_count {
                    self.store
                        .upsert_wanted_item(&SubscriptionWantedItemRow {
                            id: 0,
                            subscription_id: sub_id,
                            media_item_id: media_id,
                            kind: media.kind.clone(),
                            season_number: season,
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
                        })
                        .await?;
                }
            }
        }

        info!(subscription_id = sub_id, title = %media.title, "subscription created");
        Ok(sub_id)
    }

    pub async fn pause_subscription(&self, subscription_id: i64) -> Result<()> {
        self.store
            .update_subscription_status(subscription_id, "paused")
            .await
    }

    pub async fn resume_subscription(&self, subscription_id: i64) -> Result<()> {
        self.store
            .update_subscription_status(subscription_id, "active")
            .await
    }

    pub async fn delete_subscription(&self, subscription_id: i64) -> Result<u64> {
        let _ = self
            .store
            .delete_user_preference(
                SUB_META_USER_KEY,
                &format!("sub:{subscription_id}:gap_meta"),
            )
            .await;
        let _ = self
            .store
            .delete_user_preference(
                SUB_META_USER_KEY,
                &format!("sub:{subscription_id}:pinned_shares"),
            )
            .await;
        self.store.delete_subscription(subscription_id).await
    }

    /// Confirms a season has AT LEAST `min_episode` (floor) episodes (Go `ApplyEpisodeFloor` semantics — FIX P0-13).
    ///
    /// Never deletes or skips existing valid episodes below `min_episode`!
    /// Instead, expands missing placeholder `wanted` items `1..=min_episode` (reconciling against
    /// `emby_shadow_episodes` and `organizer_records` so already-owned episodes stay `fulfilled`),
    /// persists the floor, re-activates `completed` subscriptions if new gaps open, and returns
    /// the number of newly expanded placeholder wanted items.
    pub async fn apply_episode_floor(
        &self,
        subscription_id: i64,
        season: i64,
        min_episode: i64,
    ) -> Result<u64> {
        if season < 0 {
            return Err(HexError::InvalidInput("invalid season number".into()));
        }
        if min_episode <= 0 || min_episode > MAX_EPISODE_FLOOR {
            return Err(HexError::InvalidInput(format!(
                "episode floor must be in 1..={MAX_EPISODE_FLOOR}"
            )));
        }
        let sub = self
            .store
            .get_subscription(subscription_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("subscription {subscription_id} not found"))
            })?;
        let media = self
            .store
            .get_media_item(sub.media_item_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("media_item {} not found", sub.media_item_id))
            })?;

        let mut meta = self.load_gap_meta(subscription_id).await?;
        meta.episode_floors.insert(season, min_episode);
        self.save_gap_meta(subscription_id, &meta).await?;

        let existing = self.store.list_wanted_items(subscription_id).await?;
        let existing_set: HashSet<(i64, i64)> = existing
            .iter()
            .map(|w| (w.season_number, w.episode_number))
            .collect();

        // Check Emby shadow + organizer records so newly expanded placeholders already in library become fulfilled.
        let emby_owned = self.load_emby_owned_map(&media, None).await?;
        let org_owned = self.load_organizer_owned_map(&media).await?;
        let now_str = Utc::now().to_rfc3339();
        let cap_opt = meta.episode_caps.get(&season);

        let mut expanded = 0_u64;
        for ep in 1..=min_episode {
            if let Some(cap) = cap_opt
                && !cap.covers(ep)
            {
                continue;
            }
            if existing_set.contains(&(season, ep)) {
                continue;
            }
            let (status, emby_synced, file_path, fulfilled_at) =
                if let Some(sh_path) = emby_owned.get(&(season, ep)) {
                    (
                        "fulfilled".to_owned(),
                        true,
                        sh_path.clone(),
                        Some(now_str.clone()),
                    )
                } else if let Some(org_path) = org_owned.get(&(season, ep)) {
                    (
                        "fulfilled".to_owned(),
                        false,
                        org_path.clone(),
                        Some(now_str.clone()),
                    )
                } else {
                    ("wanted".to_owned(), false, String::new(), None)
                };

            self.store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id,
                    media_item_id: media.id,
                    kind: media.kind.clone(),
                    season_number: season,
                    episode_number: ep,
                    in_scope: true,
                    air_date: String::new(),
                    status,
                    search_attempts: 0,
                    current_file_path: file_path,
                    current_storage_id: sub.target_storage_id.clone(),
                    active_info_hash: String::new(),
                    emby_synced,
                    grabbed_at: None,
                    fulfilled_at,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await?;
            expanded += 1;
        }

        self.recompute_subscription_status(subscription_id).await?;
        let _ = self
            .store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id,
                event_type: "episode_floor".into(),
                summary: format!(
                    "确认第 {season} 季至少 {min_episode} 集，向上展开 {expanded} 个占位追踪工单"
                ),
                ..Default::default()
            })
            .await;

        Ok(expanded)
    }

    /// Applies an explicit per-season tracking window `[cap.start, cap.end]` (Go `EpisodeCap` semantics):
    /// marks out-of-window episodes `< start` (or `> end`) as `in_scope = false` (skipping open wanted ones
    /// without destroying fulfilled history), and expands missing episodes inside the window when `cap.end` is set.
    pub async fn apply_episode_cap(
        &self,
        subscription_id: i64,
        season: i64,
        cap: EpisodeCap,
    ) -> Result<u64> {
        let sub = self
            .store
            .get_subscription(subscription_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("subscription {subscription_id} not found"))
            })?;
        let media = self
            .store
            .get_media_item(sub.media_item_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("media_item {} not found", sub.media_item_id))
            })?;

        let mut meta = self.load_gap_meta(subscription_id).await?;
        meta.episode_caps.insert(season, cap);
        self.save_gap_meta(subscription_id, &meta).await?;

        let existing = self.store.list_wanted_items(subscription_id).await?;
        let mut affected = 0_u64;
        let mut seen_eps = HashSet::new();

        for mut w in existing {
            if w.season_number != season || w.episode_number <= 0 {
                continue;
            }
            seen_eps.insert(w.episode_number);
            let should_be_in_scope = cap.covers(w.episode_number);
            if !should_be_in_scope && w.in_scope {
                w.in_scope = false;
                if w.status == "wanted" || w.status == "waiting" || w.status == "awaiting_subtitles"
                {
                    w.status = "skipped".into();
                }
                self.store.upsert_wanted_item(&w).await?;
                affected += 1;
            } else if should_be_in_scope && !w.in_scope {
                w.in_scope = true;
                if w.status == "skipped" {
                    w.status = "wanted".into();
                }
                self.store.upsert_wanted_item(&w).await?;
                affected += 1;
            }
        }

        if let Some(end) = cap.end {
            let start = cap.start.max(1);
            let upper = end.min(MAX_EPISODE_FLOOR);
            for ep in start..=upper {
                if !seen_eps.contains(&ep) {
                    self.store
                        .upsert_wanted_item(&SubscriptionWantedItemRow {
                            id: 0,
                            subscription_id,
                            media_item_id: media.id,
                            kind: media.kind.clone(),
                            season_number: season,
                            episode_number: ep,
                            in_scope: true,
                            air_date: String::new(),
                            status: "wanted".into(),
                            search_attempts: 0,
                            current_file_path: String::new(),
                            current_storage_id: sub.target_storage_id.clone(),
                            active_info_hash: String::new(),
                            emby_synced: false,
                            grabbed_at: None,
                            fulfilled_at: None,
                            created_at: String::new(),
                            updated_at: String::new(),
                        })
                        .await?;
                    affected += 1;
                }
            }
        }

        self.recompute_subscription_status(subscription_id).await?;
        Ok(affected)
    }

    /// Records observed higher episode evidence (from PT/Douban) without mutating wanted items automatically.
    pub async fn record_episode_evidence(
        &self,
        subscription_id: i64,
        season: i64,
        site_ep: i64,
        site_title: &str,
        douban_count: i64,
    ) -> Result<()> {
        if season < 0 || (site_ep <= 0 && douban_count <= 0) {
            return Ok(());
        }
        let mut meta = self.load_gap_meta(subscription_id).await?;
        let ev = meta.episode_evidence.entry(season).or_default();
        let mut changed = false;
        if site_ep > ev.site_episode {
            ev.site_episode = site_ep;
            ev.site_title = site_title.to_owned();
            changed = true;
        }
        if douban_count > ev.douban_count {
            ev.douban_count = douban_count;
            changed = true;
        }
        if changed {
            self.save_gap_meta(subscription_id, &meta).await?;
            self.recompute_subscription_status(subscription_id).await?;
        }
        Ok(())
    }

    /// Dismisses a season's over-episode hint so completed subscriptions can settle cleanly.
    pub async fn dismiss_episode_hint(&self, subscription_id: i64, season: i64) -> Result<()> {
        let mut meta = self.load_gap_meta(subscription_id).await?;
        if let Some(ev) = meta.episode_evidence.get_mut(&season) {
            ev.dismissed_max = ev.site_episode.max(ev.douban_count);
            ev.dismissed_at = Utc::now().to_rfc3339();
            self.save_gap_meta(subscription_id, &meta).await?;
            self.recompute_subscription_status(subscription_id).await?;
        }
        Ok(())
    }

    /// Returns un-dismissed hints where site/douban evidence exceeds known season counts + floors.
    pub async fn pending_episode_hints(&self, subscription_id: i64) -> Result<Vec<EpisodeHint>> {
        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(Vec::new());
        };
        let seasons = self.store.list_media_seasons(sub.media_item_id).await?;
        let meta = self.load_gap_meta(subscription_id).await?;
        Ok(compute_pending_hints(&seasons, &meta))
    }

    /// Full 3-source gap reconciliation (`emby_shadow_episodes` + `organizer_records` [`success`/`succeeded`] + Emby movie library)
    /// and derived `active <-> completed` status state machine (never touches `paused`).
    pub async fn reconcile_subscription(
        &self,
        subscription_id: i64,
        emby_lookup: Option<&dyn EmbyLibraryLookup>,
    ) -> Result<ReconcileReport> {
        let sub = self
            .store
            .get_subscription(subscription_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("subscription {subscription_id} not found"))
            })?;
        let media = self
            .store
            .get_media_item(sub.media_item_id)
            .await?
            .ok_or_else(|| {
                HexError::NotFound(format!("media_item {} not found", sub.media_item_id))
            })?;
        let seasons = self.store.list_media_seasons(media.id).await?;
        let meta = self.load_gap_meta(subscription_id).await?;
        let selected_seasons: Vec<i64> =
            serde_json::from_str(&sub.seasons_json).unwrap_or_default();

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let expected = compute_expected_units(
            &media,
            &seasons,
            &selected_seasons,
            sub.follow_future,
            &meta.episode_caps,
            &meta.episode_floors,
            now,
        );
        let expected_map: HashMap<(i64, i64), ExpectedUnit> = expected
            .iter()
            .map(|u| ((u.season_number, u.episode_number), u.clone()))
            .collect();

        let existing = self.store.list_wanted_items(subscription_id).await?;
        let existing_map: HashMap<(i64, i64), SubscriptionWantedItemRow> = existing
            .into_iter()
            .map(|w| ((w.season_number, w.episode_number), w))
            .collect();

        let emby_owned = self.load_emby_owned_map(&media, emby_lookup).await?;
        let org_owned = self.load_organizer_owned_map(&media).await?;

        let mut created_units = 0_usize;
        let mut updated_units = 0_usize;

        // 1. Non-destructive update of existing wanted items.
        for (&key, orig) in &existing_map {
            let mut row = orig.clone();
            let u_opt = expected_map.get(&key);
            let in_expected = u_opt.is_some();
            let mut changed = false;

            if row.in_scope != in_expected {
                row.in_scope = in_expected;
                changed = true;
            }
            if let Some(u) = u_opt
                && !u.air_date.is_empty()
                && row.air_date != u.air_date
            {
                row.air_date = u.air_date.clone();
                changed = true;
            }
            if in_expected && row.status == "wanted" {
                if let Some(emby_path) = emby_owned.get(&key) {
                    row.status = "fulfilled".into();
                    row.emby_synced = true;
                    if !emby_path.is_empty() {
                        row.current_file_path = emby_path.clone();
                    }
                    row.fulfilled_at = Some(now_str.clone());
                    changed = true;
                } else if let Some(org_path) = org_owned.get(&key) {
                    row.status = "fulfilled".into();
                    if !org_path.is_empty() {
                        row.current_file_path = org_path.clone();
                    }
                    row.fulfilled_at = Some(now_str.clone());
                    changed = true;
                }
            } else if in_expected
                && row.status == "fulfilled"
                && !row.emby_synced
                && let Some(emby_path) = emby_owned.get(&key)
            {
                row.emby_synced = true;
                if row.current_file_path.is_empty() && !emby_path.is_empty() {
                    row.current_file_path = emby_path.clone();
                }
                changed = true;
            }

            if changed {
                self.store.upsert_wanted_item(&row).await?;
                updated_units += 1;
            }
        }

        // 2. Create missing expected wanted items.
        for u in &expected {
            let key = (u.season_number, u.episode_number);
            if existing_map.contains_key(&key) {
                continue;
            }
            let (status, emby_synced, current_file_path, fulfilled_at) =
                if let Some(emby_path) = emby_owned.get(&key) {
                    (
                        "fulfilled".to_owned(),
                        true,
                        emby_path.clone(),
                        Some(now_str.clone()),
                    )
                } else if let Some(org_path) = org_owned.get(&key) {
                    (
                        "fulfilled".to_owned(),
                        false,
                        org_path.clone(),
                        Some(now_str.clone()),
                    )
                } else {
                    ("wanted".to_owned(), false, String::new(), None)
                };

            self.store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id,
                    media_item_id: media.id,
                    kind: media.kind.clone(),
                    season_number: u.season_number,
                    episode_number: u.episode_number,
                    in_scope: true,
                    air_date: u.air_date.clone(),
                    status,
                    search_attempts: 0,
                    current_file_path,
                    current_storage_id: sub.target_storage_id.clone(),
                    active_info_hash: String::new(),
                    emby_synced,
                    grabbed_at: None,
                    fulfilled_at,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await?;
            created_units += 1;
        }

        let all_wanted = self.store.list_wanted_items(subscription_id).await?;
        let new_status = self.recompute_subscription_status(subscription_id).await?;

        // 3. Sync schedule obligations / movie search schedules.
        let _ = sync_schedule_obligations(
            &self.store,
            &sub,
            &media,
            &seasons,
            &all_wanted,
            DEFAULT_MOVIE_GRACE_DAYS,
            now,
        )
        .await;

        let mut total_in_scope = 0_usize;
        let mut fulfilled_count = 0_usize;
        let mut emby_fulfilled = 0_usize;
        let mut organizer_fulfilled = 0_usize;
        let mut missing_count = 0_usize;
        for w in &all_wanted {
            if !w.in_scope {
                continue;
            }
            total_in_scope += 1;
            if w.status == "fulfilled" {
                fulfilled_count += 1;
                if w.emby_synced {
                    emby_fulfilled += 1;
                } else if org_owned.contains_key(&(w.season_number, w.episode_number)) {
                    organizer_fulfilled += 1;
                }
            } else if w.status != "skipped" {
                missing_count += 1;
            }
        }

        Ok(ReconcileReport {
            subscription_id,
            total_in_scope,
            fulfilled_count,
            emby_fulfilled,
            organizer_fulfilled,
            missing_count,
            previous_status: sub.status,
            new_status,
            created_units,
            updated_units,
        })
    }

    /// Recomputes derived `active <-> completed` status (strictly preserves `paused`).
    pub async fn recompute_subscription_status(&self, subscription_id: i64) -> Result<String> {
        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(String::new());
        };
        if sub.status == "paused" {
            return Ok("paused".to_owned());
        }
        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(sub.status);
        };
        let seasons = self.store.list_media_seasons(media.id).await?;
        let wanted = self.store.list_wanted_items(subscription_id).await?;
        let meta = self.load_gap_meta(subscription_id).await?;

        let now = Utc::now();
        let mut has_open = false;
        let mut in_scope_count = 0_usize;
        let fulfilled_in_scope_ids: Vec<i64> = wanted
            .iter()
            .filter(|w| w.in_scope && w.status == "fulfilled")
            .map(|w| w.id)
            .collect();
        let sel_states =
            load_wanted_selection_states_batch(&self.store, &fulfilled_in_scope_ids).await?;
        for w in &wanted {
            if !w.in_scope {
                continue;
            }
            in_scope_count += 1;
            if w.status != "fulfilled" {
                has_open = true;
                break;
            }
            let sel = sel_states.get(&w.id);
            if has_active_part_followup_window(&w.status, sel, now) {
                has_open = true;
                break;
            }
        }
        let hints = compute_pending_hints(&seasons, &meta);
        let is_ongoing_tv = media.kind.eq_ignore_ascii_case("tv")
            && sub.follow_future
            && is_ongoing_media_status(&media.status);

        let next_status = if has_open || !hints.is_empty() || is_ongoing_tv || in_scope_count == 0 {
            "active"
        } else {
            "completed"
        };
        if sub.status != next_status {
            self.store
                .update_subscription_status(subscription_id, next_status)
                .await?;
        }
        Ok(next_status.to_owned())
    }

    /// Convenience wrapper running 3-source reconciliation with [`StoreEmbyShadowLookup`]
    /// covering both movies (TMDB/IMDb shadow) and TV episodes (`emby_shadow_episodes`).
    pub async fn reconcile_subscription_with_shadow(
        &self,
        subscription_id: i64,
    ) -> Result<ReconcileReport> {
        if let Some(custom) = self.custom_emby_lookup() {
            return self
                .reconcile_subscription(subscription_id, Some(custom.as_ref()))
                .await;
        }
        let lookup = StoreEmbyShadowLookup::new(self.store.clone());
        self.reconcile_subscription(subscription_id, Some(&lookup))
            .await
    }

    async fn load_emby_owned_map(
        &self,
        media: &MediaItemRow,
        emby_lookup: Option<&dyn EmbyLibraryLookup>,
    ) -> Result<HashMap<(i64, i64), String>> {
        let mut map = HashMap::new();
        if let Some(lookup) = emby_lookup {
            if media.kind.eq_ignore_ascii_case("tv") {
                if media.tmdb_id > 0
                    && let Ok(Some(extra)) = lookup.tv_episodes_in_emby(media.tmdb_id).await
                {
                    for (coord, path) in extra {
                        map.entry(coord).or_insert(path);
                    }
                }
            } else if media.kind.eq_ignore_ascii_case("movie")
                && let Ok(Some(path)) = lookup
                    .find_movie_in_emby(media.tmdb_id, &media.imdb_id)
                    .await
            {
                map.insert((0, 0), path);
            }
            return Ok(map);
        }

        let store_shadow = StoreEmbyShadowLookup::new(self.store.clone());
        if media.kind.eq_ignore_ascii_case("tv") {
            if media.tmdb_id > 0 {
                let rows = self
                    .store
                    .list_emby_shadow_episodes_by_tmdb(media.tmdb_id, None)
                    .await?;
                for ep in rows {
                    if ep.episode_number > 0 {
                        map.insert((ep.season_number, ep.episode_number), ep.path);
                    }
                }
            }
        } else if media.kind.eq_ignore_ascii_case("movie")
            && let Ok(Some(path)) = store_shadow
                .find_movie_in_emby(media.tmdb_id, &media.imdb_id)
                .await
        {
            map.insert((0, 0), path);
        }
        Ok(map)
    }

    async fn load_organizer_owned_map(
        &self,
        media: &MediaItemRow,
    ) -> Result<HashMap<(i64, i64), String>> {
        let mut map = HashMap::new();
        if media.tmdb_id <= 0 {
            return Ok(map);
        }
        // `query_organizer_records_with_meta` with status="success" matches IN ('success', 'succeeded').
        let (rows, _) = self
            .store
            .query_organizer_records_with_meta(&OrganizerRecordQuery {
                status: Some("success".into()),
                media_type: Some(media.kind.clone()),
                tmdb_id: Some(media.tmdb_id),
                limit: Some(500),
                ..Default::default()
            })
            .await?;
        for r in rows {
            if r.record.message.trim().eq_ignore_ascii_case("dry-run") {
                continue;
            }
            let path = if !r.record.current_path.trim().is_empty() {
                r.record.current_path.trim().to_owned()
            } else {
                r.record.target_path.trim().to_owned()
            };
            if media.kind.eq_ignore_ascii_case("movie") {
                map.entry((0, 0)).or_insert(path);
            } else if r.record.season >= 0 && r.record.episode > 0 {
                map.entry((r.record.season, r.record.episode))
                    .or_insert(path);
            }
        }
        Ok(map)
    }

    pub async fn compute_gaps(&self, subscription_id: i64) -> Result<Vec<EpisodeGap>> {
        let items = self.store.list_wanted_items(subscription_id).await?;
        Ok(items
            .into_iter()
            .filter(|i| {
                i.in_scope
                    && matches!(
                        i.status.as_str(),
                        "wanted" | "waiting" | "awaiting_subtitles"
                    )
            })
            .map(|i| EpisodeGap {
                subscription_id: i.subscription_id,
                media_item_id: i.media_item_id,
                season_number: i.season_number,
                episode_number: i.episode_number,
                status: i.status,
            })
            .collect())
    }

    /// Match candidates against missing gaps with full Level-1 identity validation (FIX P0-13:
    /// eliminates blind movie matching!), optional RuleSet hard filtering, Cloud-First link safety,
    /// multi-episode / season-pack expansion with 7-day future air-date guard, and atomic SQLite claims.
    pub async fn plan_dispatch(
        &self,
        subscription_id: i64,
        tmdb_id: i64,
        candidates: &[CandidateInput],
        pref: &QualityPreference,
    ) -> Result<SubscriptionDispatchReport> {
        let gaps = self.compute_gaps(subscription_id).await?;
        let mut report = SubscriptionDispatchReport {
            subscription_id,
            gaps_found: gaps.len(),
            ..Default::default()
        };
        if gaps.is_empty() || candidates.is_empty() {
            return Ok(report);
        }

        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(report);
        };
        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(report);
        };
        let seasons = self.store.list_media_seasons(media.id).await?;
        let media_meta = self.load_media_identity_meta(media.id).await?;

        let mut ident = MediaIdentity::from_media_row(&media, &seasons);
        ident.original_language = media_meta.original_language;
        ident.origin_countries = media_meta.origin_countries;
        ident.genre_ids = media_meta.genre_ids;
        ident.aliases = media_meta.aliases;
        ident.identity_twins = media_meta.identity_twins;
        let prepared = prepare_media_identity(ident);

        let is_rule_mode = sub.selection_mode.trim().eq_ignore_ascii_case("rule");
        let bound_rule_set = if is_rule_mode {
            let Some(rs_id) = sub.rule_set_id.filter(|&id| id > 0) else {
                let msg = "订阅已设为规则模式但未绑定规则组，已中止派发以防绕过规则护栏".to_owned();
                warn!(subscription_id, "plan_dispatch fail-closed: {msg}");
                report.warnings.push(msg);
                return Ok(report);
            };
            match load_rule_set_by_id(&self.store, rs_id).await? {
                Some(rs) => Some(rs),
                None => {
                    let msg = format!(
                        "加载绑定规则组 #{rs_id} 失败或已被删除，已中止派发以防降级为无规则派发"
                    );
                    warn!(
                        subscription_id,
                        rule_set_id = rs_id,
                        "plan_dispatch fail-closed: {msg}"
                    );
                    report.warnings.push(msg);
                    return Ok(report);
                }
            }
        } else {
            None
        };

        let all_wanted = self.store.list_wanted_items(subscription_id).await?;
        let all_wanted_ids: Vec<i64> = all_wanted.iter().map(|w| w.id).collect();
        let wanted_states = load_wanted_selection_states_batch(&self.store, &all_wanted_ids)
            .await
            .unwrap_or_default();
        let mut locked_keys: Vec<(i64, i64, String)> = Vec::new();
        for w in &all_wanted {
            if let Some(st) = wanted_states.get(&w.id)
                && !st.locked_series_key.trim().is_empty()
            {
                locked_keys.push((
                    w.season_number,
                    w.episode_number,
                    st.locked_series_key.clone(),
                ));
            }
        }
        let pending_wanted: Vec<SubscriptionWantedItemRow> = all_wanted
            .into_iter()
            .filter(|i| {
                i.in_scope
                    && matches!(
                        i.status.as_str(),
                        "wanted" | "waiting" | "awaiting_subtitles"
                    )
            })
            .collect();

        let now = Utc::now();
        let caps = DeliveryCapabilities::for_storage(&sub.target_storage_id, None);
        let eff_order = effective_delivery_order(
            bound_rule_set
                .as_ref()
                .map(|rs| rs.spec.delivery_order.as_slice())
                .unwrap_or(&[]),
            &[],
        );
        let allowed_source_ids = parse_subscription_source_ids(&sub.source_ids_json);

        struct ValidatedCandidate {
            scored: ScoredCandidate,
            matched_coords: HashSet<(i64, i64)>,
            source_rank: usize,
            tier_rank: usize,
            rank_score: f64,
        }

        let (share_dead_cache, share_skip_cache) =
            preload_share_caches(&self.store, subscription_id, candidates).await?;
        let mut validated = Vec::new();
        for c in candidates {
            let source_rank = if !allowed_source_ids.is_empty() {
                let inst = c.source_instance_id.trim();
                if inst.is_empty() {
                    allowed_source_ids.len()
                } else if let Some(idx) = allowed_source_ids
                    .iter()
                    .position(|id| id.eq_ignore_ascii_case(inst))
                {
                    idx
                } else {
                    continue;
                }
            } else {
                0
            };
            let share_code = extract_115_share_code(&c.download_url);
            if let Some(ref sc) = share_code
                && share_dead_cache.get(sc).copied().unwrap_or(false)
            {
                continue;
            }
            let link_kind = classify_resource_link(&c.download_url, &c.source_kind);
            let sk_lower = c.source_kind.trim().to_ascii_lowercase();
            let tier_rank = if !c.download_url.trim().is_empty()
                || c.requires_unlock
                || is_locked_dian115_reference(&c.external_id)
                || matches!(sk_lower.as_str(), "hexpool" | "hexpool_rapid")
            {
                let (route, rank) = route_candidate_input(c, &eff_order, &caps, &sk_lower);
                if !route.is_usable() {
                    continue;
                }
                rank
            } else {
                if link_kind == ResourceLinkKind::OtherHttps {
                    continue;
                }
                fallback_delivery_rank_for_source_kind(&sk_lower, &eff_order)
            };

            let cand_in = CandidateIdentityInput::from(c);
            let parsed = parse_candidate(&cand_in);
            let id_match = match_prepared_identity(&prepared, &cand_in, &parsed);
            if !id_match.matched || id_match.id_conflict {
                continue;
            }

            let rule_verdict_score = if let Some(ref rs) = bound_rule_set {
                let verdict = evaluate_rule_set_for_media(&media.kind, &cand_in, &parsed, &rs.spec);
                if !verdict.accepted {
                    continue;
                }
                Some(verdict.score)
            } else {
                None
            };

            let mut matched_units = match_candidate_to_pending_units(
                now,
                &media.kind,
                media.year as i32,
                &cand_in,
                &parsed,
                &id_match,
                &seasons,
                &pending_wanted,
            );
            if let Some(ref sc) = share_code
                && let Some(skipped_units) = share_skip_cache.get(sc)
                && !skipped_units.is_empty()
            {
                matched_units.retain(|u| !unit_matches_share_skip(&media.kind, u, skipped_units));
            }
            if matched_units.is_empty() {
                continue;
            }

            let coords: HashSet<(i64, i64)> = matched_units
                .iter()
                .map(|w| (w.season_number, w.episode_number))
                .collect();
            let scored = score_candidate(c, pref);
            let mut rank_score = rule_verdict_score.unwrap_or_else(|| f64::from(scored.score));
            if media.kind.eq_ignore_ascii_case("tv") {
                let cand_sk = series_key(&parsed);
                if !cand_sk.is_empty()
                    && matched_units.iter().any(|u| {
                        let locked = season_locked_series_key(u.season_number, &locked_keys);
                        !locked.is_empty() && locked == cand_sk
                    })
                {
                    rank_score += 12.0;
                }
            }
            validated.push(ValidatedCandidate {
                scored,
                matched_coords: coords,
                source_rank,
                tier_rank,
                rank_score,
            });
        }

        // Custom subscription source priority (when configured), then Delivery-order (Cloud-First)
        // ranking, then descending rule/stickiness score, then scorer tie-break.
        validated.sort_by(|a, b| {
            a.source_rank
                .cmp(&b.source_rank)
                .then_with(|| a.tier_rank.cmp(&b.tier_rank))
                .then_with(|| b.rank_score.total_cmp(&a.rank_score))
                .then_with(|| b.scored.score.cmp(&a.scored.score))
        });

        let _ = tmdb_id;
        for gap in &gaps {
            let matched = validated.iter().find(|v| {
                v.matched_coords
                    .contains(&(gap.season_number, gap.episode_number))
            });
            let Some(best) = matched else {
                continue;
            };
            let scope_key = episode_claim_scope_key(subscription_id, gap.season_number);
            let expires_at = (now + ChronoDuration::hours(24)).to_rfc3339();
            let claimed = self
                .store
                .try_claim_episode(
                    &scope_key,
                    gap.episode_number,
                    subscription_id,
                    &best.scored.input.fingerprint,
                    &best.scored.input.source_kind,
                    "subscription_engine",
                    Some(&expires_at),
                )
                .await?;
            if claimed {
                report
                    .claimed_episodes
                    .push((gap.season_number, gap.episode_number));
                report.best_candidates.push(best.scored.clone());
            } else {
                report.skipped_already_claimed += 1;
            }
        }
        Ok(report)
    }

    /// Unified candidate evaluation facade combining:
    /// 1. Level-1 `MediaIdentityMeta` verification (aliases, language, country, animation isolation, twins)
    /// 2. Level-2 `RuleSet` hard filtering & upgrade ladder
    /// 3. `SmartWaiting` deferral/release (`waiting` / `awaiting_subtitles` persisted to `WantedSelectionState`)
    /// 4. Upgrade / wash decision for already-fulfilled units, resolving old cloud `remote_file_id`
    ///    via Stage 2A `Store::resolve_remote_file_id_by_path` (`remote_file_cache` / `files`).
    pub async fn evaluate_candidates_with_smart_and_upgrade(
        &self,
        subscription_id: i64,
        candidates: &[CandidateInput],
        opts: &CandidateEvalOptions,
    ) -> Result<CandidateEvalReport> {
        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(CandidateEvalReport {
                subscription_id,
                ..Default::default()
            });
        };
        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(CandidateEvalReport {
                subscription_id,
                selection_mode: sub.selection_mode,
                ..Default::default()
            });
        };

        let now = opts.now.unwrap_or_else(Utc::now);
        let seasons = self.store.list_media_seasons(media.id).await?;
        let media_meta = self.load_media_identity_meta(media.id).await?;
        let mut ident = MediaIdentity::from_media_row(&media, &seasons);
        if !media_meta.original_language.trim().is_empty() {
            ident.original_language = media_meta.original_language.clone();
        }
        if !media_meta.origin_countries.is_empty() {
            ident.origin_countries = media_meta.origin_countries.clone();
        }
        if !media_meta.genre_ids.is_empty() {
            ident.genre_ids = media_meta.genre_ids.clone();
        }
        if !media_meta.aliases.is_empty() {
            ident.aliases.extend(media_meta.aliases.iter().cloned());
        }
        if !media_meta.identity_twins.is_empty() {
            ident.identity_twins = media_meta.identity_twins.clone();
        }
        let prepared = prepare_media_identity(ident);

        let is_rule_mode = sub.selection_mode.trim().eq_ignore_ascii_case("rule");
        let bound_rule_set = if is_rule_mode {
            let Some(rs_id) = sub.rule_set_id.filter(|&id| id > 0) else {
                let msg =
                    "订阅已设为规则模式但未绑定规则组，已中止评估与派发以防绕过规则护栏".to_owned();
                warn!(subscription_id, "evaluate_candidates fail-closed: {msg}");
                return Ok(CandidateEvalReport {
                    subscription_id,
                    selection_mode: sub.selection_mode,
                    warnings: vec![msg],
                    ..Default::default()
                });
            };
            match load_rule_set_by_id(&self.store, rs_id).await? {
                Some(rs) => Some(rs),
                None => {
                    let msg = format!(
                        "加载绑定规则组 #{rs_id} 失败或已被删除，已中止评估与派发以防降级为智能模式"
                    );
                    warn!(
                        subscription_id,
                        rule_set_id = rs_id,
                        "evaluate_candidates fail-closed: {msg}"
                    );
                    return Ok(CandidateEvalReport {
                        subscription_id,
                        selection_mode: sub.selection_mode,
                        warnings: vec![msg],
                        ..Default::default()
                    });
                }
            }
        } else {
            None
        };

        let mut smart_policy = if let Some(ref custom) = opts.smart_policy {
            custom.clone()
        } else {
            let mem = load_smart_memory(&self.store).await.unwrap_or_default();
            let mut pol = mem.defaults;
            if !mem.watchable_languages.is_empty() {
                pol.watchable_languages = mem.watchable_languages;
            }
            pol
        };

        let is_smart_mode = sub.selection_mode.trim().is_empty()
            || sub.selection_mode.trim().eq_ignore_ascii_case("smart");
        // Align with Go `upgrade.go:418`: per-subscription `upgrade_enabled` enables smart wash
        // even when the global `smart_policy.allow_upgrade` default is false.
        if is_smart_mode && sub.upgrade_enabled {
            smart_policy.allow_upgrade = true;
        }
        let allow_upgrade = sub.upgrade_enabled
            && if let Some(ref rs) = bound_rule_set {
                rs.upgrade_enabled
            } else if is_smart_mode {
                smart_policy.allow_upgrade
            } else {
                true
            };

        let all_wanted = self.store.list_wanted_items(subscription_id).await?;
        let (blacklisted_fps, blacklisted_keys) = self
            .store
            .list_blacklisted_keys_for_subscription(subscription_id)
            .await?;
        let import_lead = estimate_import_lead_time(&all_wanted);

        let all_wanted_ids: Vec<i64> = all_wanted.iter().map(|w| w.id).collect();
        let prev_states = load_wanted_selection_states_batch(&self.store, &all_wanted_ids).await?;
        let mut locked_keys: Vec<(i64, i64, String)> = Vec::new();
        for w in &all_wanted {
            if let Some(st) = prev_states.get(&w.id)
                && !st.locked_series_key.trim().is_empty()
            {
                locked_keys.push((
                    w.season_number,
                    w.episode_number,
                    st.locked_series_key.clone(),
                ));
            }
        }

        let open_units: Vec<SubscriptionWantedItemRow> = all_wanted
            .iter()
            .filter(|w| {
                w.in_scope
                    && matches!(
                        w.status.as_str(),
                        "wanted" | "waiting" | "awaiting_subtitles"
                    )
            })
            .cloned()
            .collect();

        let upgrade_units: Vec<SubscriptionWantedItemRow> = if allow_upgrade {
            all_wanted
                .iter()
                .filter(|w| {
                    w.in_scope
                        && w.status == "fulfilled"
                        && !w.current_file_path.trim().is_empty()
                        && !prev_states.get(&w.id).is_some_and(|s| s.upgrade_pending)
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let mut match_scope_units = open_units.clone();
        match_scope_units.extend(upgrade_units.iter().cloned());

        let mut report = CandidateEvalReport {
            subscription_id,
            selection_mode: sub.selection_mode.clone(),
            ..Default::default()
        };
        if match_scope_units.is_empty() || candidates.is_empty() {
            return Ok(report);
        }

        let caps = opts.delivery_capabilities.clone().unwrap_or_else(|| {
            let explicit_prov = opts
                .target_storage_provider
                .as_deref()
                .map(normalize_storage_provider)
                .filter(|s| !s.is_empty());
            DeliveryCapabilities::for_storage(&sub.target_storage_id, explicit_prov.as_deref())
        });
        let eff_order = effective_delivery_order(
            &opts.delivery_order,
            bound_rule_set
                .as_ref()
                .map(|rs| rs.spec.delivery_order.as_slice())
                .unwrap_or(&[]),
        );
        let allowed_source_ids = parse_subscription_source_ids(&sub.source_ids_json);

        struct EvalCand {
            cand_in: CandidateIdentityInput,
            parsed: crate::identity::ParsedCandidate,
            scored: ScoredCandidate,
            matched_unit_ids: HashSet<i64>,
            source_rank: usize,
            tier_rank: usize,
            rank_score: f64,
            delivery_route: Option<DeliveryRoute>,
            is_watchable: bool,
        }

        let (share_dead_cache, share_skip_cache) =
            preload_share_caches(&self.store, subscription_id, candidates).await?;
        let mut evaluated: Vec<EvalCand> = Vec::new();
        for c in candidates {
            if crate::orchestrator::is_candidate_blacklisted(
                &c.fingerprint,
                &c.info_hash,
                &c.download_url,
                &blacklisted_fps,
                &blacklisted_keys,
            ) {
                continue;
            }
            let source_rank = if !allowed_source_ids.is_empty() {
                let inst = c.source_instance_id.trim();
                if inst.is_empty() {
                    allowed_source_ids.len()
                } else if let Some(idx) = allowed_source_ids
                    .iter()
                    .position(|id| id.eq_ignore_ascii_case(inst))
                {
                    idx
                } else {
                    continue;
                }
            } else {
                0
            };
            let share_code = extract_115_share_code(&c.download_url);
            if let Some(ref sc) = share_code
                && share_dead_cache.get(sc).copied().unwrap_or(false)
            {
                continue;
            }
            let link_kind = classify_resource_link(&c.download_url, &c.source_kind);
            let sk_lower = c.source_kind.trim().to_ascii_lowercase();
            let (tier_rank, delivery_route) = if !c.download_url.trim().is_empty()
                || c.requires_unlock
                || is_locked_dian115_reference(&c.external_id)
                || matches!(sk_lower.as_str(), "hexpool" | "hexpool_rapid")
            {
                let (route, rank) = route_candidate_input(c, &eff_order, &caps, &sk_lower);
                if !route.is_usable() {
                    continue;
                }
                (rank, Some(route))
            } else {
                if link_kind == ResourceLinkKind::OtherHttps {
                    continue;
                }
                (
                    fallback_delivery_rank_for_source_kind(&sk_lower, &eff_order),
                    None,
                )
            };
            let cand_in = CandidateIdentityInput::from(c);
            let parsed = parse_candidate(&cand_in);
            let id_match = match_prepared_identity(&prepared, &cand_in, &parsed);
            if !id_match.matched || id_match.id_conflict {
                continue;
            }
            let base_rank_score = if let Some(ref rs) = bound_rule_set {
                let verdict = evaluate_rule_set_for_media(&media.kind, &cand_in, &parsed, &rs.spec);
                if !verdict.accepted {
                    continue;
                }
                verdict.score
            } else {
                if is_smart_mode && smart_eligible(&cand_in, &parsed, &smart_policy).is_err() {
                    continue;
                }
                let (res_rank, src_rank) =
                    quality_vector(&parsed.resolution, &parsed.source_tier).unwrap_or((0, 0));
                f64::from(res_rank * 100 + src_rank * 10)
            };

            let mut matched = match_candidate_to_pending_units(
                now,
                &media.kind,
                media.year as i32,
                &cand_in,
                &parsed,
                &id_match,
                &seasons,
                &match_scope_units,
            );
            if let Some(ref sc) = share_code
                && let Some(skipped_units) = share_skip_cache.get(sc)
                && !skipped_units.is_empty()
            {
                matched.retain(|u| !unit_matches_share_skip(&media.kind, u, skipped_units));
            }
            if matched.is_empty() {
                continue;
            }
            let mut rank_score = base_rank_score;
            if media.kind.eq_ignore_ascii_case("tv") {
                let cand_sk = series_key(&parsed);
                if !cand_sk.is_empty()
                    && matched.iter().any(|u| {
                        let locked = season_locked_series_key(u.season_number, &locked_keys);
                        !locked.is_empty() && locked == cand_sk
                    })
                {
                    rank_score += 12.0;
                }
            }
            let matched_unit_ids: HashSet<i64> = matched.iter().map(|u| u.id).collect();
            let scored = score_candidate(c, &opts.pref);
            let is_watchable =
                watchable(&prepared.media, &parsed, &smart_policy.watchable_languages);
            evaluated.push(EvalCand {
                cand_in,
                parsed,
                scored,
                matched_unit_ids,
                source_rank,
                tier_rank,
                rank_score,
                delivery_route,
                is_watchable,
            });
        }

        // Custom subscription source priority (when configured), then strict delivery_order
        // (Cloud-First) ranking, then descending RuleSet/Smart + stickiness score, then tie-break.
        evaluated.sort_by(|a, b| {
            a.source_rank
                .cmp(&b.source_rank)
                .then_with(|| a.tier_rank.cmp(&b.tier_rank))
                .then_with(|| b.rank_score.total_cmp(&a.rank_score))
                .then_with(|| b.scored.score.cmp(&a.scored.score))
        });

        // 1. Evaluate open gaps (with SmartWaiting deferral/release when in smart mode)
        for mut w in open_units {
            let matching: Vec<&EvalCand> = evaluated
                .iter()
                .filter(|e| e.matched_unit_ids.contains(&w.id))
                .collect();
            if matching.is_empty() {
                report.decisions.push(UnitCandidateDecision {
                    wanted_id: w.id,
                    season_number: w.season_number,
                    episode_number: w.episode_number,
                    action: UnitEvalAction::NoMatch,
                    selected_candidate: None,
                    fallback_candidates: Vec::new(),
                    target_quality: None,
                    locked_series_key: String::new(),
                    smart_state: None,
                    wash_target: None,
                    delivery_route: None,
                    reason: "无符合 L1 身份与规则集的候选源".into(),
                });
                continue;
            }

            let watchable_matching: Vec<&EvalCand> = matching
                .iter()
                .copied()
                .filter(|e| e.is_watchable)
                .collect();
            let best_watchable = watchable_matching.first().copied();
            let best_raw_title = matching
                .iter()
                .find(|e| !e.is_watchable)
                .map(|e| e.cand_in.title.as_str())
                .unwrap_or("");

            if is_smart_mode && bound_rule_set.is_none() {
                let locked_sk = season_locked_series_key(w.season_number, &locked_keys);
                let decision = evaluate_smart_wait_decision(
                    &media.kind,
                    w.episode_number as i32,
                    &w.air_date,
                    prev_states.get(&w.id),
                    best_watchable.map(|e| (&e.cand_in, &e.parsed)),
                    best_raw_title,
                    &smart_policy,
                    &opts.release_history,
                    &locked_sk,
                    import_lead,
                    now,
                    opts.force_immediate,
                );
                match decision.action {
                    SmartWaitAction::Waiting => {
                        if let Some(wu) = decision.state.as_ref().and_then(|s| s.wait_until) {
                            report.earliest_wait_until = Some(match report.earliest_wait_until {
                                Some(existing) if existing <= wu => existing,
                                _ => wu,
                            });
                        }
                        w.status = "waiting".into();
                        let _ = self.store.upsert_wanted_item(&w).await;
                        let _ =
                            save_wanted_selection_state(&self.store, w.id, decision.state.as_ref())
                                .await;
                        report.waiting_count += 1;
                        let reason = decision
                            .state
                            .as_ref()
                            .map(|s| s.reason.clone())
                            .unwrap_or_default();
                        let fallbacks: Vec<ScoredCandidate> = watchable_matching
                            .iter()
                            .skip(1)
                            .map(|e| e.scored.clone())
                            .collect();
                        report.decisions.push(UnitCandidateDecision {
                            wanted_id: w.id,
                            season_number: w.season_number,
                            episode_number: w.episode_number,
                            action: UnitEvalAction::Waiting,
                            selected_candidate: best_watchable.map(|e| e.scored.clone()),
                            fallback_candidates: fallbacks,
                            target_quality: best_watchable.map(|e| snapshot_from_parsed(&e.parsed)),
                            locked_series_key: best_watchable
                                .map(|e| series_key(&e.parsed))
                                .unwrap_or_default(),
                            smart_state: decision.state,
                            wash_target: None,
                            delivery_route: best_watchable.and_then(|e| e.delivery_route.clone()),
                            reason,
                        });
                    }
                    SmartWaitAction::AwaitingSubtitles => {
                        if let Some(wu) = decision.state.as_ref().and_then(|s| s.wait_until) {
                            report.earliest_wait_until = Some(match report.earliest_wait_until {
                                Some(existing) if existing <= wu => existing,
                                _ => wu,
                            });
                        }
                        w.status = "awaiting_subtitles".into();
                        let _ = self.store.upsert_wanted_item(&w).await;
                        let _ =
                            save_wanted_selection_state(&self.store, w.id, decision.state.as_ref())
                                .await;
                        report.awaiting_subtitles_count += 1;
                        let reason = decision
                            .state
                            .as_ref()
                            .map(|s| s.reason.clone())
                            .unwrap_or_default();
                        report.decisions.push(UnitCandidateDecision {
                            wanted_id: w.id,
                            season_number: w.season_number,
                            episode_number: w.episode_number,
                            action: UnitEvalAction::AwaitingSubtitles,
                            selected_candidate: None,
                            fallback_candidates: Vec::new(),
                            target_quality: None,
                            locked_series_key: String::new(),
                            smart_state: decision.state,
                            wash_target: None,
                            delivery_route: None,
                            reason,
                        });
                    }
                    SmartWaitAction::Dispatch => {
                        if let Some(best) = best_watchable {
                            let fallbacks: Vec<ScoredCandidate> = watchable_matching
                                .iter()
                                .skip(1)
                                .map(|e| e.scored.clone())
                                .collect();
                            report.dispatch_count += 1;
                            report.decisions.push(UnitCandidateDecision {
                                wanted_id: w.id,
                                season_number: w.season_number,
                                episode_number: w.episode_number,
                                action: UnitEvalAction::Dispatch,
                                selected_candidate: Some(best.scored.clone()),
                                fallback_candidates: fallbacks,
                                target_quality: Some(snapshot_from_parsed(&best.parsed)),
                                locked_series_key: series_key(&best.parsed),
                                smart_state: None,
                                wash_target: None,
                                delivery_route: best.delivery_route.clone(),
                                reason: "智能选源放行投递".into(),
                            });
                        } else {
                            report.decisions.push(UnitCandidateDecision {
                                wanted_id: w.id,
                                season_number: w.season_number,
                                episode_number: w.episode_number,
                                action: UnitEvalAction::NoMatch,
                                selected_candidate: None,
                                fallback_candidates: Vec::new(),
                                target_quality: None,
                                locked_series_key: String::new(),
                                smart_state: None,
                                wash_target: None,
                                delivery_route: None,
                                reason: "无可用可看候选源".into(),
                            });
                        }
                    }
                }
            } else {
                // Rule mode owns its own language/subtitle constraints; do NOT let global Smart
                // `watchable_languages` override RuleSet ranking.
                let (best, fallbacks) = if bound_rule_set.is_some() {
                    let best = matching[0];
                    let fallbacks: Vec<ScoredCandidate> =
                        matching.iter().skip(1).map(|e| e.scored.clone()).collect();
                    (best, fallbacks)
                } else {
                    let best = best_watchable.unwrap_or(matching[0]);
                    let fallbacks: Vec<ScoredCandidate> = if best_watchable.is_some() {
                        watchable_matching
                            .iter()
                            .skip(1)
                            .copied()
                            .chain(matching.iter().copied().filter(|e| !e.is_watchable))
                            .map(|e| e.scored.clone())
                            .collect()
                    } else {
                        matching.iter().skip(1).map(|e| e.scored.clone()).collect()
                    };
                    (best, fallbacks)
                };
                report.dispatch_count += 1;
                report.decisions.push(UnitCandidateDecision {
                    wanted_id: w.id,
                    season_number: w.season_number,
                    episode_number: w.episode_number,
                    action: UnitEvalAction::Dispatch,
                    selected_candidate: Some(best.scored.clone()),
                    fallback_candidates: fallbacks,
                    target_quality: Some(snapshot_from_parsed(&best.parsed)),
                    locked_series_key: series_key(&best.parsed),
                    smart_state: None,
                    wash_target: None,
                    delivery_route: best.delivery_route.clone(),
                    reason: "规则集/手动模式匹配放行".into(),
                });
            }
        }

        // 2. Evaluate fulfilled units eligible for quality upgrade / wash:
        // Filter `matching` to strictly upgrading candidates BEFORE picking the winner and
        // building `fallback_candidates`, so a lower-quality higher-tier cloud share cannot
        // shadow a strictly higher-quality PT upgrade candidate.
        for w in upgrade_units {
            let matching: Vec<&EvalCand> = evaluated
                .iter()
                .filter(|e| {
                    e.matched_unit_ids.contains(&w.id)
                        && (bound_rule_set.is_some() || e.is_watchable)
                })
                .collect();
            if matching.is_empty() {
                continue;
            }

            // P0-1: Match Go `upgrade.go:371-381` — never synthesize a `version = 1` empty-dimension
            // snapshot from clean organized paths (e.g. `Dune (2021).mkv`), which would otherwise
            // trick Rule/Smart mode into downgrading & deleting an existing 4K/REMUX file!
            let persisted_quality = prev_states
                .get(&w.id)
                .and_then(|s| s.current_quality.clone())
                .filter(|q| q.version > 0);
            let current_quality = if let Some(q) = persisted_quality {
                q
            } else {
                let cur_parsed = parse_candidate(&CandidateIdentityInput {
                    title: w.current_file_path.clone(),
                    ..Default::default()
                });
                let mut inferred = snapshot_from_parsed(&cur_parsed);
                if inferred.resolution.trim().is_empty() && inferred.source_tier.trim().is_empty() {
                    inferred.version = 0;
                }
                inferred
            };
            if (bound_rule_set.is_some() || is_smart_mode) && current_quality.version <= 0 {
                continue;
            }

            if let Some(ref rs) = bound_rule_set
                && rs.upgrade_enabled
                && rule_upgrade_cutoff_reached(&current_quality, &rs.spec, &rs.upgrade_ladder)
            {
                continue;
            }

            let mut upgrading: Vec<(&EvalCand, QualitySnapshot, String)> = Vec::new();
            for cand in matching {
                let incoming_quality = snapshot_from_parsed(&cand.parsed);
                let (should_wash, wash_reason) = if let Some(ref rs) = bound_rule_set
                    && rs.upgrade_enabled
                {
                    if is_rule_upgrade(
                        &incoming_quality,
                        &current_quality,
                        &rs.spec,
                        &rs.upgrade_ladder,
                    ) {
                        (
                            true,
                            format!(
                                "规则集洗版升级：{} {} -> {} {}",
                                current_quality.resolution,
                                current_quality.source_tier,
                                incoming_quality.resolution,
                                incoming_quality.source_tier
                            ),
                        )
                    } else {
                        (false, String::new())
                    }
                } else if is_smart_mode {
                    if is_smart_upgrade(
                        &prepared.media,
                        &incoming_quality,
                        &current_quality,
                        &smart_policy,
                    ) {
                        (
                            true,
                            format!(
                                "智能洗版升级：{} {} -> {} {}",
                                current_quality.resolution,
                                current_quality.source_tier,
                                incoming_quality.resolution,
                                incoming_quality.source_tier
                            ),
                        )
                    } else {
                        (false, String::new())
                    }
                } else {
                    let d = evaluate_upgrade(
                        &w.current_file_path,
                        &cand.scored.input,
                        &opts.pref,
                        opts.upgrade_min_delta,
                        opts.upgrade_cutoff_score,
                    );
                    (d.should_upgrade, d.reason)
                };
                if should_wash {
                    upgrading.push((cand, incoming_quality, wash_reason));
                }
            }

            if upgrading.is_empty() {
                continue;
            }

            let (best, incoming_quality, wash_reason) = upgrading[0].clone();
            let fallbacks: Vec<ScoredCandidate> = upgrading
                .iter()
                .skip(1)
                .map(|(c, _, _)| c.scored.clone())
                .collect();

            let old_storage = if !w.current_storage_id.trim().is_empty() {
                w.current_storage_id.as_str()
            } else {
                sub.target_storage_id.as_str()
            };
            let wash_target = build_wash_target_info(
                &self.store,
                old_storage,
                &w.current_file_path,
                Some(current_quality),
                incoming_quality.clone(),
                wash_reason.clone(),
            )
            .await?;
            report.upgrade_wash_count += 1;
            report.decisions.push(UnitCandidateDecision {
                wanted_id: w.id,
                season_number: w.season_number,
                episode_number: w.episode_number,
                action: UnitEvalAction::UpgradeWash,
                selected_candidate: Some(best.scored.clone()),
                fallback_candidates: fallbacks,
                target_quality: Some(incoming_quality),
                locked_series_key: series_key(&best.parsed),
                smart_state: None,
                wash_target: Some(wash_target),
                delivery_route: best.delivery_route.clone(),
                reason: wash_reason,
            });
        }

        Ok(report)
    }
}

async fn preload_share_caches(
    store: &Store,
    subscription_id: i64,
    candidates: &[CandidateInput],
) -> Result<(HashMap<String, bool>, HashMap<String, HashSet<String>>)> {
    let mut codes = Vec::new();
    let mut seen = HashSet::new();
    for c in candidates {
        if let Some(sc) = extract_115_share_code(&c.download_url)
            && seen.insert(sc.clone())
        {
            codes.push(sc);
        }
    }
    if codes.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let statuses = store.load_share_list_cache_statuses_batch(&codes).await?;
    let mut dead_map = HashMap::with_capacity(statuses.len());
    for (code, row) in statuses {
        let is_dead = matches!(
            row.status.trim().to_ascii_lowercase().as_str(),
            "expired" | "banned"
        );
        dead_map.insert(code, is_dead);
    }

    let skips = store
        .load_share_skips_batch(subscription_id, &codes)
        .await?;
    let mut skip_map = HashMap::with_capacity(skips.len());
    for (code, row) in skips {
        let set: HashSet<String> = serde_json::from_str::<Vec<String>>(&row.checked_units_json)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !set.is_empty() {
            skip_map.insert(code, set);
        }
    }
    Ok((dead_map, skip_map))
}

fn unit_matches_share_skip(
    media_kind: &str,
    unit: &SubscriptionWantedItemRow,
    skipped: &HashSet<String>,
) -> bool {
    if skipped.is_empty() {
        return false;
    }
    for key in wanted_unit_keys(media_kind, std::slice::from_ref(unit)) {
        if skipped.contains(&key.to_ascii_lowercase()) {
            return true;
        }
    }
    if !media_kind.trim().eq_ignore_ascii_case("movie")
        && (unit.season_number > 0 || unit.episode_number > 0)
    {
        let padded = format!("s{:02}e{:02}", unit.season_number, unit.episode_number);
        if skipped.contains(&padded) {
            return true;
        }
    }
    false
}

fn fallback_delivery_rank_for_source_kind(sk_lower: &str, order: &[String]) -> usize {
    let channel = match sk_lower {
        "hexpool" | "hexpool_rapid" => "hexpool_rapid",
        "115_share" | "cloud_share" | "pansou" | "dian115" | "tg" => "cloud_share",
        "magnet" | "ed2k" => "cloud_offline",
        "torrent" | "pt" => "pt_upload",
        _ => "cloud_share",
    };
    order
        .iter()
        .position(|s| s.trim().eq_ignore_ascii_case(channel))
        .map(|idx| idx * 2)
        .unwrap_or(order.len() * 2 + 1)
}

pub fn compute_pending_hints(
    seasons: &[MediaSeasonRow],
    meta: &SubscriptionGapMeta,
) -> Vec<EpisodeHint> {
    if meta.episode_evidence.is_empty() {
        return Vec::new();
    }
    let mut known_max: HashMap<i64, i64> = HashMap::new();
    for sc in seasons {
        if sc.season_number < 0 {
            continue;
        }
        let mut m = sc.episode_count;
        for ep in parse_season_episodes(&sc.episodes_json) {
            if ep.number > m {
                m = ep.number;
            }
        }
        known_max.insert(sc.season_number, m);
    }

    let mut hints = Vec::new();
    for (&sn, ev) in &meta.episode_evidence {
        let suggested = ev.site_episode.max(ev.douban_count);
        if suggested <= 0 {
            continue;
        }
        let known = known_max.get(&sn).copied().unwrap_or(0);
        let floor = meta.episode_floors.get(&sn).copied().unwrap_or(0);
        let current_cap = known.max(floor);
        if suggested <= current_cap || ev.dismissed_max >= suggested {
            continue;
        }
        hints.push(EpisodeHint {
            season_number: sn,
            known_count: known,
            floor,
            suggested,
            site_episode: ev.site_episode,
            site_title: ev.site_title.clone(),
            douban_count: ev.douban_count,
        });
    }
    hints.sort_by_key(|h| h.season_number);
    hints
}

fn parse_subscription_source_ids(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Vec::new();
    }
    let Ok(items) = serde_json::from_str::<Vec<String>>(trimmed) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let s = item.trim();
        if s.is_empty()
            || out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(s))
        {
            continue;
        }
        out.push(s.to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_db::{Database, EmbyShadowEpisodeRow, OrganizerRecordRow};

    struct StaticEmbyMovieLookup {
        has_movie: bool,
    }

    #[async_trait]
    impl EmbyLibraryLookup for StaticEmbyMovieLookup {
        async fn movie_in_emby_library(&self, _tmdb_id: i64) -> Result<bool> {
            Ok(self.has_movie)
        }
    }

    #[tokio::test]
    async fn subscribes_computes_gaps_prevents_double_claim_and_applies_positive_episode_floor() {
        let db = Database::open_in_memory().await.unwrap();
        let engine = SubscriptionEngine::new(db.store().clone());

        let media = MediaItemRow {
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
        };
        let sub_id = engine
            .subscribe_media(&media, &[(2, 3)], "115-main")
            .await
            .unwrap();
        let gaps = engine.compute_gaps(sub_id).await.unwrap();
        assert_eq!(gaps.len(), 3);

        let candidates = vec![CandidateInput {
            fingerprint: "fp1".into(),
            source_kind: "tg".into(),
            title: "Severance.S02E01.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/test".into(),
            receive_code: "abcd".into(),
            size_bytes: 3_500_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let r1 = engine
            .plan_dispatch(sub_id, 95396, &candidates, &QualityPreference::default())
            .await
            .unwrap();
        assert_eq!(r1.claimed_episodes, vec![(2, 1)]);

        // Second concurrent dispatch must skip already claimed episode
        let r2 = engine
            .plan_dispatch(sub_id, 95396, &candidates, &QualityPreference::default())
            .await
            .unwrap();
        assert!(r2.claimed_episodes.is_empty());
        assert_eq!(r2.skipped_already_claimed, 1);

        // Pause / resume lifecycle
        engine.pause_subscription(sub_id).await.unwrap();
        assert_eq!(
            db.store()
                .get_subscription(sub_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "paused"
        );
        engine.resume_subscription(sub_id).await.unwrap();
        assert_eq!(
            db.store()
                .get_subscription(sub_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );

        // Positive Go episode_floor semantics: floor=6 EXPANDS S02E04..S02E06 without deleting E01..E03!
        let expanded = engine.apply_episode_floor(sub_id, 2, 6).await.unwrap();
        assert_eq!(expanded, 3);
        let gaps_after_floor = engine.compute_gaps(sub_id).await.unwrap();
        assert_eq!(gaps_after_floor.len(), 6);
        assert_eq!(
            gaps_after_floor
                .iter()
                .map(|g| g.episode_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6]
        );

        // EpisodeCap skips episodes below start without deleting valid higher episodes
        let cap_changed = engine
            .apply_episode_cap(
                sub_id,
                2,
                EpisodeCap {
                    start: 3,
                    end: Some(6),
                },
            )
            .await
            .unwrap();
        assert_eq!(cap_changed, 2);
        let remaining_gaps = engine.compute_gaps(sub_id).await.unwrap();
        assert_eq!(
            remaining_gaps
                .iter()
                .map(|g| g.episode_number)
                .collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );

        let deleted = engine.delete_subscription(sub_id).await.unwrap();
        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn movie_dispatch_rejects_unrelated_candidate_instead_of_blind_matching() {
        let db = Database::open_in_memory().await.unwrap();
        let engine = SubscriptionEngine::new(db.store().clone());

        let movie = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: String::new(),
            title: "沙丘2".into(),
            original_title: "Dune: Part Two".into(),
            year: 2024,
            status: "Released".into(),
            release_date: "2024-03-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let sub_id = engine
            .subscribe_media(&movie, &[], "115-main")
            .await
            .unwrap();

        // Completely unrelated movie + wrong year + trailer + quark share must ALL be rejected!
        let bad_candidates = vec![
            CandidateInput {
                fingerprint: "wrong-movie".into(),
                source_kind: "tg".into(),
                title: "Oppenheimer.2023.2160p.BluRay.REMUX.HEVC.中字.mkv".into(),
                download_url: "https://115cdn.com/s/wrong1".into(),
                receive_code: "1234".into(),
                size_bytes: 50_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "trailer".into(),
                source_kind: "tg".into(),
                title: "Dune.Part.Two.2024.Trailer.2160p.mkv".into(),
                download_url: "https://115cdn.com/s/tr1".into(),
                receive_code: "1234".into(),
                size_bytes: 500_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "quark".into(),
                source_kind: "pansou".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
                download_url: "https://pan.quark.cn/s/abc12345".into(),
                receive_code: String::new(),
                size_bytes: 15_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
        ];
        let r_bad = engine
            .plan_dispatch(
                sub_id,
                693134,
                &bad_candidates,
                &QualityPreference::default(),
            )
            .await
            .unwrap();
        assert!(r_bad.claimed_episodes.is_empty());

        // Real matching 115 candidate succeeds
        let good_candidate = vec![CandidateInput {
            fingerprint: "dune2-ok".into(),
            source_kind: "tg".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/dune2ok".into(),
            receive_code: "8888".into(),
            size_bytes: 18_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let r_good = engine
            .plan_dispatch(
                sub_id,
                693134,
                &good_candidate,
                &QualityPreference::default(),
            )
            .await
            .unwrap();
        assert_eq!(r_good.claimed_episodes, vec![(0, 0)]);
        assert_eq!(r_good.best_candidates[0].input.fingerprint, "dune2-ok");
    }

    #[tokio::test]
    async fn reconciles_three_sources_emby_shadow_organizer_and_transitions_status() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let tv = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 7001,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "国产热剧".into(),
            original_title: "国产热剧".into(),
            year: 2026,
            status: "Ended".into(),
            release_date: "2026-01-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let sub_id = engine.subscribe_media(&tv, &[(1, 3)], "115").await.unwrap();

        // Ep1 & Ep2 in Emby shadow; Ep3 in organizer_records with status="succeeded"
        store
            .upsert_emby_shadow_episodes_batch(&[
                EmbyShadowEpisodeRow {
                    item_id: "emby-1".into(),
                    tmdb_id: 7001,
                    season_number: 1,
                    episode_number: 1,
                    path: "/tv/国产热剧/S01E01.strm".into(),
                    ..Default::default()
                },
                EmbyShadowEpisodeRow {
                    item_id: "emby-2".into(),
                    tmdb_id: 7001,
                    season_number: 1,
                    episode_number: 2,
                    path: "/tv/国产热剧/S01E02.strm".into(),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        store
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id: 1,
                task_index: 0,
                task_name: "default".into(),
                media_type: "tv".into(),
                status: "succeeded".into(),
                original_name: "S01E03.mkv".into(),
                original_path: "/inbox/S01E03.mkv".into(),
                current_path: "/tv/国产热剧/S01E03.mkv".into(),
                remote_file_id: "fid3".into(),
                pick_code: String::new(),
                sha1: String::new(),
                file_size: 1_000_000,
                target_name: "S01E03.mkv".into(),
                target_path: "/tv/国产热剧/S01E03.mkv".into(),
                tmdb_id: 7001,
                tmdb_title: "国产热剧".into(),
                tmdb_year: 2026,
                season: 1,
                episode: 3,
                quality: "2160p".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                message: String::new(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // All 3 episodes satisfied across Emby shadow + organizer_records -> auto-transitions to completed!
        let rep = engine.reconcile_subscription(sub_id, None).await.unwrap();
        assert_eq!(rep.fulfilled_count, 3);
        assert_eq!(rep.emby_fulfilled, 2);
        assert_eq!(rep.organizer_fulfilled, 1);
        assert_eq!(rep.missing_count, 0);
        assert_eq!(rep.new_status, "completed");

        // Expanding episode floor to 5 re-activates subscription and adds 2 wanted placeholders!
        let expanded = engine.apply_episode_floor(sub_id, 1, 5).await.unwrap();
        assert_eq!(expanded, 2);
        assert_eq!(
            store
                .get_subscription(sub_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert_eq!(engine.compute_gaps(sub_id).await.unwrap().len(), 2);

        // Movie library lookup fulfills movie subscription and marks completed!
        let movie = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 88888,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Inception".into(),
            original_title: "Inception".into(),
            year: 2010,
            status: "Released".into(),
            release_date: "2010-07-16".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let m_sub = engine.subscribe_media(&movie, &[], "115").await.unwrap();
        let lookup = StaticEmbyMovieLookup { has_movie: true };
        let m_rep = engine
            .reconcile_subscription(m_sub, Some(&lookup))
            .await
            .unwrap();
        assert_eq!(m_rep.fulfilled_count, 1);
        assert_eq!(m_rep.new_status, "completed");

        // Paused subscription must remain paused during reconcile & apply_episode_floor
        engine.pause_subscription(sub_id).await.unwrap();
        let paused_rep = engine.reconcile_subscription(sub_id, None).await.unwrap();
        assert_eq!(paused_rep.new_status, "paused");
        let _ = engine.apply_episode_floor(sub_id, 1, 6).await.unwrap();
        assert_eq!(
            store
                .get_subscription(sub_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "paused"
        );
    }

    #[tokio::test]
    async fn smart_waiting_upgrade_wash_remote_id_emby_shadow_movies_and_identity_meta_builder() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());
        let now = Utc::now();

        // 1. Test MediaIdentityMeta builder from TmdbSubscriptionDetails + persistence by subscription_id
        let details = TmdbSubscriptionDetails {
            kind: "tv".into(),
            tmdb_id: 95396,
            imdb_id: "tt11280740".into(),
            title: "人生切割术".into(),
            original_title: "Severance".into(),
            year: Some(2022),
            original_language: "en".into(),
            origin_countries: vec!["US".into()],
            genre_ids: vec![18, 9648],
            aliases: vec!["人生切割术".into(), "Severance".into(), "离职".into()],
            ..Default::default()
        };
        let built_meta = MediaIdentityMeta::from_tmdb_subscription_details(&details);
        assert_eq!(built_meta.tmdb_id, 95396);
        assert_eq!(built_meta.imdb_id, "tt11280740");
        assert_eq!(built_meta.original_language, "en");
        assert!(built_meta.aliases.contains(&"离职".to_owned()));

        let tv = MediaItemRow {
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
        };
        let sub_id = engine
            .subscribe_media(&tv, &[(2, 2)], "115-main")
            .await
            .unwrap();
        engine
            .save_subscription_identity_meta(sub_id, &built_meta)
            .await
            .unwrap();
        let loaded_meta = engine
            .load_subscription_identity_meta(sub_id)
            .await
            .unwrap();
        assert_eq!(loaded_meta.imdb_id, "tt11280740");
        assert_eq!(loaded_meta.original_language, "en");

        // Enable upgrades on this subscription & mark Ep2 as fulfilled 1080p with remote_file_cache entry
        let mut sub_row = store.get_subscription(sub_id).await.unwrap().unwrap();
        sub_row.upgrade_enabled = true;
        // Re-create or update via wanted items & smart policy
        let mut wanted = store.list_wanted_items(sub_id).await.unwrap();
        // Ep1 aired today -> smart wait applies!
        wanted[0].air_date = now.format("%Y-%m-%d").to_string();
        store.upsert_wanted_item(&wanted[0]).await.unwrap();
        // Ep2 already fulfilled at 1080p WEB-DL with Chinese subs
        wanted[1].status = "fulfilled".into();
        wanted[1].current_storage_id = "115-main".into();
        wanted[1].current_file_path =
            "/Media/TV/Severance (2022)/Season 2/Severance - S02E02 - 1080p.WEB-DL.中字.mkv".into();
        store.upsert_wanted_item(&wanted[1]).await.unwrap();
        store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "115-main".into(),
                parent_path: "/Media/TV/Severance (2022)/Season 2".into(),
                path:
                    "/Media/TV/Severance (2022)/Season 2/Severance - S02E02 - 1080p.WEB-DL.中字.mkv"
                        .into(),
                file_id: "fid-old-1080p".into(),
                parent_id: "dir-sev-s2".into(),
                name: "Severance - S02E02 - 1080p.WEB-DL.中字.mkv".into(),
                is_dir: false,
                size: 2_000_000_000,
                pick_code: "pc-old-1080p".into(),
                sha1: "OLDSHA1080".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // 2a. Foreign raw candidate (no zh subs) for Ep1 with zh-only watchable policy -> AwaitingSubtitles!
        let raw_cand = vec![CandidateInput {
            fingerprint: "fp-raw-e1".into(),
            source_kind: "115_share".into(),
            title: "Severance.S02E01.2160p.WEB-DL.HEVC.mkv".into(),
            download_url: "https://115cdn.com/s/sw_raw_e1".into(),
            receive_code: "1234".into(),
            size_bytes: 4_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let eval_opts = CandidateEvalOptions {
            smart_policy: Some(SmartPolicy::default()), // watchable_languages = ["zh"], target = 2160p web-dl
            now: Some(now),
            ..Default::default()
        };
        let rep_raw = engine
            .evaluate_candidates_with_smart_and_upgrade(sub_id, &raw_cand, &eval_opts)
            .await
            .unwrap();
        assert_eq!(rep_raw.awaiting_subtitles_count, 1);
        assert_eq!(
            rep_raw.decisions[0].action,
            UnitEvalAction::AwaitingSubtitles
        );

        // 2b. Watchable 1080p candidate for Ep1 (below 2160p target, aired today) -> Waiting!
        let sub_1080p_cand = vec![CandidateInput {
            fingerprint: "fp-1080-e1".into(),
            source_kind: "115_share".into(),
            title: "Severance.S02E01.1080p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/sw_1080_e1".into(),
            receive_code: "1234".into(),
            size_bytes: 2_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let rep_wait = engine
            .evaluate_candidates_with_smart_and_upgrade(sub_id, &sub_1080p_cand, &eval_opts)
            .await
            .unwrap();
        assert_eq!(rep_wait.waiting_count, 1);
        assert_eq!(rep_wait.decisions[0].action, UnitEvalAction::Waiting);

        // 2c. Watchable 2160p candidate for Ep1 -> Dispatch immediately!
        let target_2160p_cand = vec![CandidateInput {
            fingerprint: "fp-2160-e1".into(),
            source_kind: "115_share".into(),
            title: "Severance.S02E01.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/sw_2160_e1".into(),
            receive_code: "1234".into(),
            size_bytes: 5_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let rep_disp = engine
            .evaluate_candidates_with_smart_and_upgrade(sub_id, &target_2160p_cand, &eval_opts)
            .await
            .unwrap();
        assert_eq!(rep_disp.dispatch_count, 1);
        assert_eq!(rep_disp.decisions[0].action, UnitEvalAction::Dispatch);

        // 2d. Fulfilled 1080p movie with upgrade_enabled -> UpgradeWash resolving real remote_file_id from remote_file_cache!
        let sub_upgrade_media = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: String::new(),
            title: "沙丘2".into(),
            original_title: "Dune: Part Two".into(),
            year: 2024,
            status: "Released".into(),
            release_date: "2024-03-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let um_id = store.upsert_media_item(&sub_upgrade_media).await.unwrap();
        let u_sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: um_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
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
                subscription_id: u_sub_id,
                media_item_id: um_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2024-03-01".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path:
                    "/Movies/Dune Part Two (2024)/Dune.Part.Two.2024.1080p.WEB-DL.中字.mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: None,
                fulfilled_at: Some(now.to_rfc3339()),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "115-main".into(),
                parent_path: "/Movies/Dune Part Two (2024)".into(),
                path: "/Movies/Dune Part Two (2024)/Dune.Part.Two.2024.1080p.WEB-DL.中字.mkv"
                    .into(),
                file_id: "fid-dune-1080p".into(),
                parent_id: "dir-dune".into(),
                name: "Dune.Part.Two.2024.1080p.WEB-DL.中字.mkv".into(),
                is_dir: false,
                size: 8_000_000_000,
                pick_code: "pc-dune-1080".into(),
                sha1: "SHADUNE1080".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let cand_4k = vec![CandidateInput {
            fingerprint: "fp-dune-4k".into(),
            source_kind: "115_share".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/sw_dune4k".into(),
            receive_code: "8888".into(),
            size_bytes: 20_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        }];
        let wash_rep = engine
            .evaluate_candidates_with_smart_and_upgrade(u_sub_id, &cand_4k, &eval_opts)
            .await
            .unwrap();
        assert_eq!(wash_rep.upgrade_wash_count, 1);
        assert_eq!(wash_rep.decisions[0].action, UnitEvalAction::UpgradeWash);
        let wash_target = wash_rep.decisions[0]
            .wash_target
            .as_ref()
            .expect("wash_target must be populated");
        assert_eq!(
            wash_target.old_remote_file_id.as_deref(),
            Some("fid-dune-1080p")
        );

        // 3. Emby shadow dedup for BOTH movies (by TMDB ID & IMDb ID) and TV episodes via StoreEmbyShadowLookup!
        let shadow = StoreEmbyShadowLookup::new(store.clone());
        shadow
            .record_movie_shadow(
                "emby-movie-1",
                27205,
                "tt1375666",
                "Inception",
                "/Movies/Inception (2010)/Inception (2010).strm",
            )
            .await
            .unwrap();
        // Record another movie indexed ONLY by IMDb ID
        shadow
            .record_movie_shadow(
                "emby-movie-imdb-only",
                0,
                "tt0816692",
                "Interstellar",
                "/Movies/Interstellar (2014)/Interstellar (2014).strm",
            )
            .await
            .unwrap();

        let movie_tmdb = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 27205,
            imdb_id: "tt1375666".into(),
            douban_id: String::new(),
            title: "Inception".into(),
            original_title: "Inception".into(),
            year: 2010,
            status: "Released".into(),
            release_date: "2010-07-16".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let m_sub_tmdb = engine
            .subscribe_media(&movie_tmdb, &[], "115")
            .await
            .unwrap();
        let m_rep_tmdb = engine
            .reconcile_subscription_with_shadow(m_sub_tmdb)
            .await
            .unwrap();
        assert_eq!(m_rep_tmdb.emby_fulfilled, 1);
        assert_eq!(m_rep_tmdb.new_status, "completed");

        // IMDb-matched movie ALSO deduped automatically even when passing `None`!
        let movie_imdb = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 157336,
            imdb_id: "tt0816692".into(),
            douban_id: String::new(),
            title: "Interstellar".into(),
            original_title: "Interstellar".into(),
            year: 2014,
            status: "Released".into(),
            release_date: "2014-11-07".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let m_sub_imdb = engine
            .subscribe_media(&movie_imdb, &[], "115")
            .await
            .unwrap();
        let m_rep_imdb = engine
            .reconcile_subscription(m_sub_imdb, None)
            .await
            .unwrap();
        assert_eq!(m_rep_imdb.emby_fulfilled, 1);
        assert_eq!(m_rep_imdb.new_status, "completed");
    }

    #[tokio::test]
    async fn engine_handles_named_115_accounts_blocks_other_https_and_honors_custom_delivery_order()
    {
        let db = Database::open_in_memory().await.unwrap();
        let engine = SubscriptionEngine::new(db.store().clone());

        let movie = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: String::new(),
            title: "沙丘2".into(),
            original_title: "Dune: Part Two".into(),
            year: 2024,
            status: "Released".into(),
            release_date: "2024-03-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let sub_vip = engine
            .subscribe_media(&movie, &[], "115-vip")
            .await
            .unwrap();

        // 1. Named 115 account `"115-vip"` MUST reject third-party shares AND OtherHttps links!
        let unsafe_cands = vec![
            CandidateInput {
                fingerprint: "fp-quark".into(),
                source_kind: "cloud_share".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
                download_url: "https://pan.quark.cn/s/quark001".into(),
                receive_code: String::new(),
                size_bytes: 15_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-other-https".into(),
                source_kind: "tg".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
                download_url: "https://example.com/posts/dune-part-two".into(),
                receive_code: String::new(),
                size_bytes: 15_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-xunlei".into(),
                source_kind: "pansou".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
                download_url: "https://pan.xunlei.com/s/xunlei001".into(),
                receive_code: String::new(),
                size_bytes: 15_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
        ];
        let rep_blocked = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_vip,
                &unsafe_cands,
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep_blocked.dispatch_count, 0);
        assert_eq!(rep_blocked.decisions[0].action, UnitEvalAction::NoMatch);

        // 2. Custom `delivery_order` preferring `hexpool_rapid` over `cloud_share` on `"115-vip"`
        let share_cand = CandidateInput {
            fingerprint: "fp-115-share".into(),
            source_kind: "115_share".into(),
            title: "Dune.Part.Two.2024.2160p.REMUX.DV.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/sw_dune_vip?password=1234".into(),
            receive_code: "1234".into(),
            size_bytes: 45_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        };
        let hp_cand = CandidateInput {
            fingerprint: "hexpool:0123456789ABCDEF0123456789ABCDEF01234567".into(),
            source_kind: "hexpool".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: String::new(),
            receive_code: String::new(),
            size_bytes: 18_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        };

        let rep_hp_first = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_vip,
                &[share_cand.clone(), hp_cand.clone()],
                &CandidateEvalOptions {
                    force_immediate: true,
                    delivery_order: vec!["hexpool_rapid".into(), "cloud_share".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep_hp_first.dispatch_count, 1);
        assert_eq!(
            rep_hp_first.decisions[0]
                .selected_candidate
                .as_ref()
                .unwrap()
                .input
                .fingerprint,
            hp_cand.fingerprint
        );
        assert_eq!(
            rep_hp_first.decisions[0].delivery_route,
            Some(DeliveryRoute::HexpoolRapid)
        );

        // Default order (`cloud_share` before `hexpool_rapid`) picks 115 share on `"115-vip"`
        let rep_default = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_vip,
                &[share_cand, hp_cand],
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep_default.dispatch_count, 1);
        assert_eq!(
            rep_default.decisions[0].delivery_route,
            Some(DeliveryRoute::CloudShare {
                provider: "115".into()
            })
        );
    }

    #[tokio::test]
    async fn smart_mode_ignores_stale_rule_set_id_and_subscribe_media_omits_default_task_index() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let movie = MediaItemRow {
            id: 0,
            kind: "movie".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: String::new(),
            title: "沙丘2".into(),
            original_title: "Dune: Part Two".into(),
            year: 2024,
            status: "Released".into(),
            release_date: "2024-03-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        // 1. P1-22: subscribe_media must NOT hardcode organizer_task_index: Some(0)
        let default_sub_id = engine
            .subscribe_media(&movie, &[], "115-main")
            .await
            .unwrap();
        let default_sub = store
            .get_subscription(default_sub_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(default_sub.organizer_task_index, None);

        // 2. P1-17: Create a strict REMUX-only rule set that rejects WEB-DL candidates
        let strict_spec = crate::ruleset::RuleSetSpec {
            source_tiers: vec!["remux".into()],
            ..Default::default()
        };
        let rs_id = store
            .save_subscription_rule_set(&hexgate_db::SubscriptionRuleSetRow {
                id: 0,
                name: "RemuxOnly".into(),
                is_default: false,
                priority: 100,
                match_rules_json: "{}".into(),
                spec_json: serde_json::to_string(&strict_spec).unwrap(),
                upgrade_enabled: false,
                upgrade_ladder_json: "[]".into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let mut second_movie = movie.clone();
        second_movie.id = 0;
        second_movie.tmdb_id = 693135;
        second_movie.imdb_id = String::new();
        second_movie.title = "Dune: Messiah".into();
        second_movie.original_title = "Dune: Messiah".into();
        second_movie.year = 2026;
        let media_id = store.upsert_media_item(&second_movie).await.unwrap();
        // Subscription switched back to `"smart"` mode but still carrying a stale `rule_set_id`
        let smart_stale_sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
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
                subscription_id: smart_stale_sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2024-03-01".into(),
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

        let webdl_cand = vec![CandidateInput {
            fingerprint: "fp-webdl-smart".into(),
            source_kind: "115_share".into(),
            title: "Dune.Messiah.2026.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/sw_dune_webdl".into(),
            receive_code: "1234".into(),
            size_bytes: 18_000_000_000,
            ..Default::default()
        }];

        // Smart mode MUST ignore stale rule_set_id in both evaluate & plan_dispatch!
        let smart_eval = engine
            .evaluate_candidates_with_smart_and_upgrade(
                smart_stale_sub_id,
                &webdl_cand,
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(smart_eval.dispatch_count, 1);
        assert_eq!(smart_eval.decisions[0].action, UnitEvalAction::Dispatch);

        let smart_plan = engine
            .plan_dispatch(
                smart_stale_sub_id,
                693135,
                &webdl_cand,
                &QualityPreference::default(),
            )
            .await
            .unwrap();
        assert_eq!(smart_plan.claimed_episodes, vec![(0, 0)]);

        // Meanwhile, explicit `"rule"` mode with the same `rule_set_id` MUST enforce the REMUX-only filter!
        let mut third_movie = second_movie.clone();
        third_movie.tmdb_id = 693136;
        let rule_media_id = store.upsert_media_item(&third_movie).await.unwrap();
        let rule_sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: rule_media_id,
                status: "active".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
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
                subscription_id: rule_sub_id,
                media_item_id: rule_media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2024-03-01".into(),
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

        let rule_eval = engine
            .evaluate_candidates_with_smart_and_upgrade(
                rule_sub_id,
                &webdl_cand,
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rule_eval.dispatch_count, 0);
        assert_eq!(rule_eval.decisions[0].action, UnitEvalAction::NoMatch);
    }

    #[tokio::test]
    async fn rule_mode_fails_closed_when_rule_set_is_none_or_deleted() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let movie = MediaItemRow {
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
        };
        let cand = vec![CandidateInput {
            fingerprint: "fp-inc-1".into(),
            source_kind: "cloud_share".into(),
            title: "Inception.2010.2160p.WEB-DL.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/sw_inc_fc?password=1234".into(),
            receive_code: "1234".into(),
            size_bytes: 8_000_000_000,
            ..Default::default()
        }];

        for (idx, missing_rs_id) in [None, Some(999_999)].into_iter().enumerate() {
            let mut m = movie.clone();
            m.tmdb_id += idx as i64;
            let cur_media_id = store.upsert_media_item(&m).await.unwrap();
            let sub_id = store
                .create_subscription(&SubscriptionRow {
                    id: 0,
                    media_item_id: cur_media_id,
                    status: "active".into(),
                    selection_mode: "rule".into(),
                    rule_set_id: missing_rs_id,
                    seasons_json: "[]".into(),
                    follow_future: false,
                    target_storage_id: "115-main".into(),
                    playback_storage_id: "115-main".into(),
                    organizer_task_index: None,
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
                    media_item_id: cur_media_id,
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

            let plan = engine
                .plan_dispatch(sub_id, 27205, &cand, &QualityPreference::default())
                .await
                .unwrap();
            assert!(
                plan.claimed_episodes.is_empty() && plan.best_candidates.is_empty(),
                "plan_dispatch must fail closed for rule_set_id={missing_rs_id:?}"
            );
            assert!(!plan.warnings.is_empty());

            let eval = engine
                .evaluate_candidates_with_smart_and_upgrade(
                    sub_id,
                    &cand,
                    &CandidateEvalOptions {
                        force_immediate: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(eval.dispatch_count, 0);
            assert_eq!(eval.upgrade_wash_count, 0);
            assert!(eval.decisions.is_empty());
            assert!(!eval.warnings.is_empty());
        }
    }

    #[tokio::test]
    async fn ruleset_preference_score_and_series_group_stickiness_bonus_rank_candidates() {
        use crate::ruleset::RuleSetSpec;
        use hexgate_db::SubscriptionRuleSetRow;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        // Part A: RuleSet explicitly prefers 1080p over 2160p -> 1080p must beat generic 2160p!
        let pref_1080_spec = RuleSetSpec {
            resolutions: vec!["1080p".into(), "2160p".into()],
            ..Default::default()
        };
        let rs_id = store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "prefer-1080p".into(),
                is_default: false,
                priority: 10,
                match_rules_json: "{}".into(),
                spec_json: serde_json::to_string(&pref_1080_spec).unwrap(),
                upgrade_enabled: false,
                upgrade_ladder_json: "[]".into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let movie = MediaItemRow {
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
        };
        let movie_media_id = store.upsert_media_item(&movie).await.unwrap();
        let movie_sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: movie_media_id,
                status: "active".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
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
                subscription_id: movie_sub_id,
                media_item_id: movie_media_id,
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

        let movie_cands = vec![
            CandidateInput {
                fingerprint: "fp-2160p".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.2160p.WEB-DL.HEVC.中字-Generic.mkv".into(),
                download_url: "https://115cdn.com/s/sw_inc2160?password=1111".into(),
                receive_code: "1111".into(),
                size_bytes: 18_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-1080p".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.1080p.WEB-DL.HEVC.中字-Preferred.mkv".into(),
                download_url: "https://115cdn.com/s/sw_inc1080?password=2222".into(),
                receive_code: "2222".into(),
                size_bytes: 6_000_000_000,
                ..Default::default()
            },
        ];

        let eval = engine
            .evaluate_candidates_with_smart_and_upgrade(
                movie_sub_id,
                &movie_cands,
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(eval.dispatch_count, 1);
        assert_eq!(
            eval.decisions[0]
                .selected_candidate
                .as_ref()
                .map(|c| c.input.fingerprint.as_str()),
            Some("fp-1080p"),
            "RuleSet preference order (1080p before 2160p) must beat generic higher resolution"
        );

        let plan = engine
            .plan_dispatch(
                movie_sub_id,
                27205,
                &movie_cands,
                &QualityPreference::default(),
            )
            .await
            .unwrap();
        assert_eq!(plan.best_candidates.len(), 1);
        assert_eq!(plan.best_candidates[0].input.fingerprint, "fp-1080p");

        // Part B: TV +12 series-group stickiness bonus breaks equal-quality tie in favor of locked group
        let tv = MediaItemRow {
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
        };
        let tv_media_id = store.upsert_media_item(&tv).await.unwrap();
        store
            .upsert_media_seasons(
                tv_media_id,
                &[MediaSeasonRow {
                    media_item_id: tv_media_id,
                    season_number: 1,
                    name: "Season 1".into(),
                    episode_count: 2,
                    air_date: "2022-02-18".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let tv_sub_id = engine
            .subscribe_media(&tv, &[(1, 2)], "115-main")
            .await
            .unwrap();
        let wanted = store.list_wanted_items(tv_sub_id).await.unwrap();
        let mut ep1 = wanted
            .iter()
            .find(|w| w.episode_number == 1)
            .unwrap()
            .clone();
        ep1.status = "fulfilled".into();
        ep1.current_file_path = "/TV/Severance/Season 1/Severance.S01E01.mkv".into();
        store.upsert_wanted_item(&ep1).await.unwrap();

        let locked_parsed = parse_candidate(&CandidateIdentityInput {
            title: "Severance.S01E01.1080p.WEB-DL.H265.中字-StickyGrp.mkv".into(),
            ..Default::default()
        });
        let locked_key = series_key(&locked_parsed);
        assert!(!locked_key.is_empty());
        save_wanted_selection_state(
            &store,
            ep1.id,
            Some(&WantedSelectionState {
                locked_series_key: locked_key,
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let tv_cands = vec![
            CandidateInput {
                fingerprint: "fp-other-grp".into(),
                source_kind: "cloud_share".into(),
                title: "Severance.S01E02.1080p.WEB-DL.H265.中字-OtherGrp.mkv".into(),
                download_url: "https://115cdn.com/s/sw_othergrp?password=1111".into(),
                receive_code: "1111".into(),
                size_bytes: 3_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-sticky-grp".into(),
                source_kind: "cloud_share".into(),
                title: "Severance.S01E02.1080p.WEB-DL.H265.中字-StickyGrp.mkv".into(),
                download_url: "https://115cdn.com/s/sw_stickygrp?password=2222".into(),
                receive_code: "2222".into(),
                size_bytes: 3_000_000_000,
                ..Default::default()
            },
        ];

        let tv_eval = engine
            .evaluate_candidates_with_smart_and_upgrade(
                tv_sub_id,
                &tv_cands,
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(tv_eval.dispatch_count, 1);
        assert_eq!(
            tv_eval.decisions[0]
                .selected_candidate
                .as_ref()
                .map(|c| c.input.fingerprint.as_str()),
            Some("fp-sticky-grp"),
            "+12 series-group stickiness bonus must prefer candidate matching locked_series_key"
        );
    }

    #[tokio::test]
    async fn excludes_expired_banned_and_skipped_shares_and_returns_ranked_fallback_candidates() {
        use hexgate_db::SubscriptionShareListCacheRow;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let movie = MediaItemRow {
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
        };
        let sub_id = engine
            .subscribe_media(&movie, &[], "115-main")
            .await
            .unwrap();

        let future_exp = (Utc::now() + ChronoDuration::days(7)).to_rfc3339();
        store
            .upsert_share_list_cache(&SubscriptionShareListCacheRow {
                share_code: "sw_expired1".into(),
                provider: "115".into(),
                status: "expired".into(),
                share_title: String::new(),
                entries_gzip: None,
                expires_at: future_exp.clone(),
                updated_at: Utc::now().to_rfc3339(),
            })
            .await
            .unwrap();
        store
            .upsert_share_list_cache(&SubscriptionShareListCacheRow {
                share_code: "sw_banned1".into(),
                provider: "115".into(),
                status: "banned".into(),
                share_title: String::new(),
                entries_gzip: None,
                expires_at: future_exp.clone(),
                updated_at: Utc::now().to_rfc3339(),
            })
            .await
            .unwrap();
        store
            .merge_share_skip_units(sub_id, "sw_skipped1", &["movie".into()], &future_exp)
            .await
            .unwrap();

        let cands = vec![
            CandidateInput {
                fingerprint: "fp-expired".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.2160p.REMUX.中字-Exp.mkv".into(),
                download_url: "https://115cdn.com/s/sw_expired1?password=aaaa".into(),
                receive_code: "aaaa".into(),
                size_bytes: 30_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-banned".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.2160p.REMUX.中字-Ban.mkv".into(),
                download_url: "https://115cdn.com/s/sw_banned1?password=bbbb".into(),
                receive_code: "bbbb".into(),
                size_bytes: 30_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-skipped".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.2160p.REMUX.中字-Skip.mkv".into(),
                download_url: "https://115cdn.com/s/sw_skipped1?password=cccc".into(),
                receive_code: "cccc".into(),
                size_bytes: 30_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-good-2160p".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.2160p.WEB-DL.HEVC.中字-A.mkv".into(),
                download_url: "https://115cdn.com/s/sw_good2160?password=1111".into(),
                receive_code: "1111".into(),
                size_bytes: 16_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-good-1080p".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.1080p.WEB-DL.HEVC.中字-B.mkv".into(),
                download_url: "https://115cdn.com/s/sw_good1080?password=2222".into(),
                receive_code: "2222".into(),
                size_bytes: 6_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-good-pt".into(),
                source_kind: "pt".into(),
                title: "Inception.2010.2160p.BluRay.REMUX.HEVC.中字-C.mkv".into(),
                download_url: "https://pt.example.org/download.php?id=10&passkey=xyz".into(),
                size_bytes: 40_000_000_000,
                ..Default::default()
            },
        ];

        let eval = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_id,
                &cands,
                &CandidateEvalOptions {
                    force_immediate: true,
                    delivery_capabilities: Some(DeliveryCapabilities {
                        storage_id: "115-main".into(),
                        storage_provider: "115".into(),
                        supports_share_transfer: true,
                        supports_offline_download: true,
                        supports_hexpool_rapid: true,
                        has_downloader: true,
                        allow_paid_lazy_unlock: true,
                        paid_unlock_allowed_instances: None,
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(eval.dispatch_count, 1);
        let d = &eval.decisions[0];
        assert_eq!(
            d.selected_candidate
                .as_ref()
                .map(|c| c.input.fingerprint.as_str()),
            Some("fp-good-2160p"),
            "expired/banned/skipped shares must be excluded; top valid cloud_share wins"
        );
        let fallback_fps: Vec<&str> = d
            .fallback_candidates
            .iter()
            .map(|c| c.input.fingerprint.as_str())
            .collect();
        assert_eq!(
            fallback_fps,
            vec!["fp-good-1080p", "fp-good-pt"],
            "remaining valid candidates must be preserved in exact Cloud-First fallback order"
        );
    }

    #[tokio::test]
    async fn rule_mode_respects_sub_upgrade_enabled_and_filters_strict_upgrades_before_winner() {
        use crate::ruleset::RuleSetSpec;
        use hexgate_db::SubscriptionRuleSetRow;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let rs_spec = RuleSetSpec {
            resolutions: vec!["2160p".into(), "1080p".into()],
            ..Default::default()
        };
        let rs_id = store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "rule-upgrade-test".into(),
                is_default: false,
                priority: 10,
                match_rules_json: "{}".into(),
                spec_json: serde_json::to_string(&rs_spec).unwrap(),
                upgrade_enabled: true,
                upgrade_ladder_json: r#"["resolution","source"]"#.into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let movie = MediaItemRow {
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
        };
        let media_id = store.upsert_media_item(&movie).await.unwrap();

        // Part A (D3-P1-3): sub.upgrade_enabled == false + rs.upgrade_enabled == true MUST NOT wash
        let sub_no_upg = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "completed".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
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
                subscription_id: sub_no_upg,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "fulfilled".into(),
                search_attempts: 0,
                current_file_path: "/Movies/Inception (2010)/Inception.2010.1080p.WEB-DL.mkv"
                    .into(),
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

        let cands = vec![
            // Higher-tier cloud_share at 1080p (NOT an upgrade over existing 1080p!)
            CandidateInput {
                fingerprint: "fp-cloud-1080p".into(),
                source_kind: "cloud_share".into(),
                title: "Inception.2010.1080p.WEB-DL.HEVC.中字-LowCloud.mkv".into(),
                download_url: "https://115cdn.com/s/sw_lowcloud?password=1111".into(),
                receive_code: "1111".into(),
                size_bytes: 5_000_000_000,
                ..Default::default()
            },
            // Lower-tier PT torrent at 2160p REMUX (IS a strict upgrade!)
            CandidateInput {
                fingerprint: "fp-pt-2160p".into(),
                source_kind: "pt".into(),
                title: "Inception.2010.2160p.BluRay.REMUX.HEVC.中字-HighPT.mkv".into(),
                download_url: "https://pt.example.org/download.php?id=55&passkey=abc".into(),
                size_bytes: 45_000_000_000,
                ..Default::default()
            },
        ];
        let eval_caps = DeliveryCapabilities {
            storage_id: "115-main".into(),
            storage_provider: "115".into(),
            supports_share_transfer: true,
            supports_offline_download: true,
            supports_hexpool_rapid: true,
            has_downloader: true,
            allow_paid_lazy_unlock: true,
            paid_unlock_allowed_instances: None,
        };

        let eval_disabled = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_no_upg,
                &cands,
                &CandidateEvalOptions {
                    force_immediate: true,
                    delivery_capabilities: Some(eval_caps.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            eval_disabled.upgrade_wash_count, 0,
            "sub.upgrade_enabled == false must NEVER wash in rule mode even if rs.upgrade_enabled == true"
        );

        // Part B (D3-P1-4): when sub.upgrade_enabled == true, lower-quality 1080p cloud_share
        // must NOT shadow the strictly upgrading 2160p PT candidate!
        store.delete_subscription(sub_no_upg).await.unwrap();
        let sub_with_upg = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "completed".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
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
                subscription_id: sub_with_upg,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2010-07-16".into(),
                status: "fulfilled".into(),
                search_attempts: 0,
                current_file_path: "/Movies/Inception (2010)/Inception.2010.1080p.WEB-DL.mkv"
                    .into(),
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

        let eval_enabled = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_with_upg,
                &cands,
                &CandidateEvalOptions {
                    force_immediate: true,
                    delivery_capabilities: Some(eval_caps),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(eval_enabled.upgrade_wash_count, 1);
        assert_eq!(
            eval_enabled.decisions[0]
                .selected_candidate
                .as_ref()
                .map(|c| c.input.fingerprint.as_str()),
            Some("fp-pt-2160p"),
            "strictly upgrading 2160p PT candidate must win over non-upgrading 1080p cloud_share"
        );
        assert!(eval_enabled.decisions[0].fallback_candidates.is_empty());
    }

    #[tokio::test]
    async fn exposes_earliest_wait_until_and_plan_dispatch_handles_awaiting_subtitles_and_id_conflict()
     {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let tv = MediaItemRow {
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
        };
        let media_id = store.upsert_media_item(&tv).await.unwrap();
        engine
            .save_media_identity_meta(
                media_id,
                &MediaIdentityMeta {
                    tmdb_id: 95396,
                    imdb_id: "tt11280740".into(),
                    title: "人生切割术".into(),
                    original_title: "Severance".into(),
                    year: 2022,
                    original_language: "en".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let sub_id = engine
            .subscribe_media(&tv, &[(1, 1)], "115-main")
            .await
            .unwrap();

        let now = Utc::now();
        let mut wanted = store.list_wanted_items(sub_id).await.unwrap();
        wanted[0].air_date = now.format("%Y-%m-%d").to_string();
        store.upsert_wanted_item(&wanted[0]).await.unwrap();

        // D3-P1-8: raw foreign episode enters awaiting_subtitles with a wait_until exposed on CandidateEvalReport
        let raw_cand = vec![CandidateInput {
            fingerprint: "fp-raw-en".into(),
            source_kind: "cloud_share".into(),
            title: "Severance.S01E01.2160p.WEB-DL.H265-RAW.mkv".into(),
            download_url: "https://115cdn.com/s/sw_rawen?password=1111".into(),
            receive_code: "1111".into(),
            size_bytes: 4_000_000_000,
            ..Default::default()
        }];
        let eval_wait = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_id,
                &raw_cand,
                &CandidateEvalOptions {
                    now: Some(now),
                    smart_policy: Some(SmartPolicy::default()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(eval_wait.awaiting_subtitles_count, 1);
        assert!(
            eval_wait.earliest_wait_until.is_some(),
            "earliest_wait_until must be populated when units enter waiting / awaiting_subtitles"
        );
        assert_eq!(
            eval_wait.earliest_wait_until,
            eval_wait.decisions[0]
                .smart_state
                .as_ref()
                .and_then(|s| s.wait_until)
        );

        // D3-P2-8: unit is now in `awaiting_subtitles`; plan_dispatch MUST include it
        // AND reject candidates with conflicting external ID!
        let conflict_and_good = vec![
            CandidateInput {
                fingerprint: "fp-conflict-imdb".into(),
                source_kind: "cloud_share".into(),
                title: "Severance.S01E01.2160p.REMUX.中字-BadId.mkv".into(),
                imdb_id: "tt9999999".into(),
                download_url: "https://115cdn.com/s/sw_badid?password=1111".into(),
                receive_code: "1111".into(),
                size_bytes: 12_000_000_000,
                ..Default::default()
            },
            CandidateInput {
                fingerprint: "fp-good-subbed".into(),
                source_kind: "cloud_share".into(),
                title: "Severance.S01E01.1080p.WEB-DL.中字-GoodId.mkv".into(),
                imdb_id: "tt11280740".into(),
                download_url: "https://115cdn.com/s/sw_goodid?password=2222".into(),
                receive_code: "2222".into(),
                size_bytes: 3_000_000_000,
                ..Default::default()
            },
        ];
        let plan = engine
            .plan_dispatch(
                sub_id,
                95396,
                &conflict_and_good,
                &QualityPreference::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            plan.gaps_found, 1,
            "compute_gaps / plan_dispatch must include awaiting_subtitles units"
        );
        assert_eq!(plan.best_candidates.len(), 1);
        assert_eq!(
            plan.best_candidates[0].input.fingerprint, "fp-good-subbed",
            "plan_dispatch must reject candidate with id_conflict"
        );
    }

    #[tokio::test]
    async fn clean_organized_path_never_triggers_downgrade_and_rule_mode_ignores_smart_watchable() {
        use crate::ruleset::RuleSetSpec;
        use hexgate_db::SubscriptionRuleSetRow;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let rs_spec = RuleSetSpec {
            resolutions: vec!["2160p".into(), "1080p".into()],
            ..Default::default()
        };
        let rs_id = store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "rule-raw-allowed".into(),
                is_default: false,
                priority: 10,
                match_rules_json: "{}".into(),
                spec_json: serde_json::to_string(&rs_spec).unwrap(),
                upgrade_enabled: true,
                upgrade_ladder_json: r#"["resolution","source"]"#.into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let movie = MediaItemRow {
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
        };
        let media_id = store.upsert_media_item(&movie).await.unwrap();

        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "completed".into(),
                selection_mode: "rule".into(),
                rule_set_id: Some(rs_id),
                seasons_json: "[]".into(),
                follow_future: false,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: true,
                source_ids_json: r#"["src-b","src-a"]"#.into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // P0-1: Clean organized path without resolution/source tags must NOT trigger wash!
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
                status: "fulfilled".into(),
                search_attempts: 0,
                current_file_path: "/Movies/Dune (2021)/Dune (2021).mkv".into(),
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

        let eval_clean = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_id,
                &[CandidateInput {
                    fingerprint: "fp-1080p-raw".into(),
                    source_kind: "cloud_share".into(),
                    source_instance_id: "src-b".into(),
                    title: "Dune.2021.1080p.WEB-DL.H265-RAW.mkv".into(),
                    download_url: "https://115cdn.com/s/sw_dune1?password=1111".into(),
                    receive_code: "1111".into(),
                    size_bytes: 6_000_000_000,
                    ..Default::default()
                }],
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            eval_clean.upgrade_wash_count, 0,
            "P0-1: clean organized path with unknown quality must NEVER trigger wash"
        );

        // Now mark wanted open and verify:
        // 1) source_ids_json whitelist rejects "src-unlisted" and prioritizes "src-b" over "src-a"
        // 2) Rule mode does NOT reorder raw "src-b" behind subbed "src-a" via watchable_languages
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

        let eval_rule = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_id,
                &[
                    CandidateInput {
                        fingerprint: "fp-unlisted".into(),
                        source_kind: "cloud_share".into(),
                        source_instance_id: "src-unlisted".into(),
                        title: "Dune.2021.2160p.BluRay.REMUX.中字-Unlisted.mkv".into(),
                        download_url: "https://115cdn.com/s/sw_unlisted?password=1111".into(),
                        receive_code: "1111".into(),
                        size_bytes: 40_000_000_000,
                        ..Default::default()
                    },
                    CandidateInput {
                        fingerprint: "fp-src-a-sub".into(),
                        source_kind: "cloud_share".into(),
                        source_instance_id: "src-a".into(),
                        title: "Dune.2021.2160p.WEB-DL.中字-SrcA.mkv".into(),
                        download_url: "https://115cdn.com/s/sw_srca?password=1111".into(),
                        receive_code: "1111".into(),
                        size_bytes: 15_000_000_000,
                        ..Default::default()
                    },
                    CandidateInput {
                        fingerprint: "fp-src-b-raw".into(),
                        source_kind: "cloud_share".into(),
                        source_instance_id: "src-b".into(),
                        title: "Dune.2021.2160p.BluRay.REMUX.HEVC-SrcB.mkv".into(),
                        download_url: "https://115cdn.com/s/sw_srcb?password=1111".into(),
                        receive_code: "1111".into(),
                        size_bytes: 45_000_000_000,
                        ..Default::default()
                    },
                ],
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(eval_rule.dispatch_count, 1);
        let d = &eval_rule.decisions[0];
        assert_eq!(
            d.selected_candidate
                .as_ref()
                .map(|c| c.input.fingerprint.as_str()),
            Some("fp-src-b-raw"),
            "Rule mode must honor source_ids_json priority & not demote raw release via Smart watchable_languages"
        );
        let fallback_fps: Vec<&str> = d
            .fallback_candidates
            .iter()
            .map(|c| c.input.fingerprint.as_str())
            .collect();
        assert_eq!(
            fallback_fps,
            vec!["fp-src-a-sub"],
            "unlisted source_instance_id must be excluded by source_ids_json whitelist"
        );
    }

    #[test]
    fn prioritize_subscriptions_places_recently_watched_first_and_completed_last() {
        let now_unix = 1_800_000_000_i64;
        let mk_sub = |id: i64, media_item_id: i64| SubscriptionRow {
            id,
            media_item_id,
            status: "active".into(),
            selection_mode: "smart".into(),
            rule_set_id: None,
            seasons_json: "[]".into(),
            follow_future: false,
            target_storage_id: String::new(),
            playback_storage_id: String::new(),
            organizer_task_index: None,
            strm_task_indexes_json: "[]".into(),
            upgrade_enabled: false,
            source_ids_json: "[]".into(),
            downloader_id: String::new(),
            last_activity_at: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let mut subs = vec![mk_sub(1, 101), mk_sub(2, 102), mk_sub(3, 103)];
        let tmdb_map = HashMap::from([
            (101_i64, 1001_i64),
            (102_i64, 1002_i64),
            (103_i64, 1003_i64),
        ]);
        let activity = HashMap::from([
            (
                1001_i64,
                HostWatchActivity {
                    tmdb_id: 1001,
                    active_watchers: 0,
                    total_play_events: 10,
                    last_played_at: Some(now_unix - 90 * 86_400),
                    all_watched: true,
                },
            ),
            (
                1003_i64,
                HostWatchActivity {
                    tmdb_id: 1003,
                    active_watchers: 1,
                    total_play_events: 4,
                    last_played_at: Some(now_unix - 3600),
                    all_watched: false,
                },
            ),
        ]);

        prioritize_subscriptions_by_watch_activity(&mut subs, &tmdb_map, &activity, now_unix);
        let ordered_ids: Vec<i64> = subs.iter().map(|s| s.id).collect();
        assert_eq!(ordered_ids, vec![3, 2, 1]);
    }

    #[tokio::test]
    async fn bug4_cross_source_blacklist_blocks_same_info_hash_and_share_code_across_fingerprints()
    {
        use hexgate_db::SubscriptionAttemptRow;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let engine = SubscriptionEngine::new(store.clone());

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 240411,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "葬送的芙莉莲".into(),
                original_title: "Sousou no Frieren".into(),
                year: 2023,
                status: "Returning Series".into(),
                release_date: "2023-09-29".into(),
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
                    episode_count: 28,
                    air_date: "2023-09-29".into(),
                    name: "Season 1".into(),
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
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: None,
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
                kind: "tv".into(),
                season_number: 1,
                episode_number: 19,
                in_scope: true,
                air_date: "2024-01-19".into(),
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

        // 1) anime-dmhy attempt blacklisted by info_hash
        store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-dmhy-1".into(),
                units_json: "[1]".into(),
                delivery_method: "cloud_offline".into(),
                info_hash: "3e6fec7c92717463176ad3274a01d525d1b9e567".into(),
                status: "failed".into(),
                blacklisted: true,
                ..Default::default()
            })
            .await
            .unwrap();
        // 2) anime-dmhy attempt blacklisted with only offline_task_id populated
        store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-dmhy-2".into(),
                units_json: "[1]".into(),
                delivery_method: "cloud_offline".into(),
                info_hash: String::new(),
                offline_task_id: "528e29d46a3779d5e7982492d42ccc06f0f68315".into(),
                status: "failed".into(),
                blacklisted: true,
                ..Default::default()
            })
            .await
            .unwrap();
        // 3) Regular cloud_share attempt blacklisted with share code
        store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-share-a".into(),
                units_json: "[1]".into(),
                delivery_method: "cloud_share".into(),
                info_hash: "share:swdeadbeef".into(),
                status: "failed".into(),
                blacklisted: true,
                ..Default::default()
            })
            .await
            .unwrap();
        // 4) Per-unit pinned_share blacklist must NOT block sibling episodes via share code
        store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "fp-pinned-unit-1".into(),
                units_json: "[99]".into(),
                delivery_method: "pinned_share".into(),
                info_hash: "share:swpinned99".into(),
                status: "failed".into(),
                blacklisted: true,
                ..Default::default()
            })
            .await
            .unwrap();

        let eval = engine
            .evaluate_candidates_with_smart_and_upgrade(
                sub_id,
                &[
                    // Duplicate BT hash from anime-mikan (different fingerprint, uppercase info_hash)
                    CandidateInput {
                        fingerprint: "fp-mikan-1".into(),
                        source_kind: "bt".into(),
                        source_instance_id: "anime-mikan".into(),
                        title: "[LoliHouse] 葬送的芙莉莲 Sousou no Frieren - 19 [WebRip 1080p HEVC-10bit AAC][CHS]".into(),
                        download_url: "magnet:?xt=urn:btih:3e6fec7c92717463176ad3274a01d525d1b9e567".into(),
                        info_hash: "3E6FEC7C92717463176AD3274A01D525D1B9E567".into(),
                        size_bytes: 500_000_000,
                        ..Default::default()
                    },
                    // Duplicate BT hash from anime-mikan matching offline_task_id via magnet URL only
                    CandidateInput {
                        fingerprint: "fp-mikan-2".into(),
                        source_kind: "bt".into(),
                        source_instance_id: "anime-mikan".into(),
                        title: "[ANi] 葬送的芙莉莲 Sousou no Frieren - 19 [1080P][Baha][WEB-DL][CHS]".into(),
                        download_url: "magnet:?xt=urn:btih:528e29d46a3779d5e7982492d42ccc06f0f68315".into(),
                        info_hash: String::new(),
                        size_bytes: 480_000_000,
                        ..Default::default()
                    },
                    // Duplicate 115 share from another source
                    CandidateInput {
                        fingerprint: "fp-share-b".into(),
                        source_kind: "cloud_share".into(),
                        source_instance_id: "share-src-b".into(),
                        title: "葬送的芙莉莲 Sousou no Frieren S01E19 1080p WEB-DL CHS.mkv".into(),
                        download_url: "https://115cdn.com/s/swdeadbeef?password=1234".into(),
                        receive_code: "1234".into(),
                        size_bytes: 600_000_000,
                        ..Default::default()
                    },
                    // Sibling unit on pinned_share must remain eligible
                    CandidateInput {
                        fingerprint: "fp-pinned-unit-2".into(),
                        source_kind: "cloud_share".into(),
                        source_instance_id: "share-pinned".into(),
                        title: "葬送的芙莉莲 Sousou no Frieren S01E19 1080p WEB-DL CHS.mkv".into(),
                        download_url: "https://115cdn.com/s/swpinned99?password=1111".into(),
                        receive_code: "1111".into(),
                        size_bytes: 620_000_000,
                        ..Default::default()
                    },
                    // Fresh unrelated BT candidate must remain eligible
                    CandidateInput {
                        fingerprint: "fp-mikan-fresh".into(),
                        source_kind: "bt".into(),
                        source_instance_id: "anime-mikan".into(),
                        title: "[SubGroup] 葬送的芙莉莲 Sousou no Frieren - 19 [1080p WEB-DL CHS]".into(),
                        download_url: "magnet:?xt=urn:btih:9999888877776666555544443333222211110000".into(),
                        info_hash: "9999888877776666555544443333222211110000".into(),
                        size_bytes: 510_000_000,
                        ..Default::default()
                    },
                ],
                &CandidateEvalOptions {
                    force_immediate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(eval.dispatch_count, 1);
        let d = &eval.decisions[0];
        let mut chosen_fps = Vec::new();
        if let Some(ref sel) = d.selected_candidate {
            chosen_fps.push(sel.input.fingerprint.as_str());
        }
        for fb in &d.fallback_candidates {
            chosen_fps.push(fb.input.fingerprint.as_str());
        }
        assert!(
            !chosen_fps.contains(&"fp-mikan-1"),
            "cross-source duplicate info_hash must be blocked: {chosen_fps:?}"
        );
        assert!(
            !chosen_fps.contains(&"fp-mikan-2"),
            "cross-source magnet matching offline_task_id must be blocked: {chosen_fps:?}"
        );
        assert!(
            !chosen_fps.contains(&"fp-share-b"),
            "cross-source duplicate 115 share_code must be blocked: {chosen_fps:?}"
        );
        assert!(
            chosen_fps.contains(&"fp-pinned-unit-2"),
            "pinned_share per-unit blacklist must NOT block sibling episodes: {chosen_fps:?}"
        );
        assert!(
            chosen_fps.contains(&"fp-mikan-fresh"),
            "fresh unrelated candidate must remain eligible: {chosen_fps:?}"
        );
    }
}
