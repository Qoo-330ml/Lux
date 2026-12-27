//! In-process bridges connecting embedded Hexgate engines directly to Lux services:
//! 1. `LuxScanBridge`: Hexgate STRM/organizer notifications -> Lux `ScanJobService` incremental scans.
//! 2. `LuxLibraryLookup`: Hexgate subscription 3-source reconciliation -> Lux `media_items` SQL.
//! 3. `LuxSegmentsBridge`: Hexgate `MediaSegmentsService` <-> Lux `media_chapters` & `/MediaSegments/{id}`.
//! 4. `record_lux_playback_event_to_hexgate`: Lux playback events -> Hexgate `PlaybackStatEvent`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path};
use std::sync::Arc;

use async_trait::async_trait;
use hexgate_core::{HexError, Result as HexResult};
use hexgate_db::{MediaSegmentRow, PlaybackStatEvent};
use hexgate_strm::InProcessScanTrigger;
use hexgate_subscription::EmbyLibraryLookup;
use serde::Serialize;
use uuid::Uuid;

use crate::{
    application::{
        hexgate::EmbeddedHexgateHandle,
        scanner::{IncrementalScanChange, ScanJobService},
        watch::ChangeKind,
    },
    domain::ids::LibraryId,
    storage::{Database, NewMediaChapterMarker, StorageError, StoredMediaChapterSegment},
};

const HEXGATE_CHAPTER_PROVIDER_ID: &str = "hexgate";
const TICKS_PER_MILLISECOND: i64 = 10_000;

/// Wires all in-process Hexgate bridges onto an initialized [`EmbeddedHexgateHandle`].
pub(crate) fn wire_hexgate_bridges(
    hexgate: &EmbeddedHexgateHandle,
    database: Database,
    scan_jobs: ScanJobService,
) {
    let scan_bridge = Arc::new(LuxScanBridge::new(database.clone(), scan_jobs));
    hexgate.state().notifier.set_in_process_trigger(scan_bridge);

    let library_lookup = Arc::new(LuxLibraryLookup::new(database));
    hexgate
        .state()
        .subscription
        .set_emby_lookup(library_lookup);
}

// =============================================================================
// Bridge 1: Hexgate STRM / Organizer -> Lux Incremental Scan
// =============================================================================

/// Bridges Hexgate's `MediaServerNotifier` directly into Lux's `ScanJobService` without any
/// loopback HTTP call or redundant filesystem watcher.
#[derive(Clone)]
pub(crate) struct LuxScanBridge {
    database: Database,
    scan_jobs: ScanJobService,
}

impl LuxScanBridge {
    pub(crate) fn new(database: Database, scan_jobs: ScanJobService) -> Self {
        Self {
            database,
            scan_jobs,
        }
    }

    async fn resolve_enabled_roots(&self) -> HexResult<Vec<(LibraryId, String, String, String)>> {
        let libraries = self
            .database
            .list_libraries()
            .await
            .map_err(|err| HexError::Other(format!("list Lux libraries failed: {err}")))?;
        let mut roots_out = Vec::new();
        for library in libraries {
            if !library.is_enabled {
                continue;
            }
            let Ok(library_uuid) = Uuid::parse_str(&library.id) else {
                continue;
            };
            let library_id = LibraryId::from(library_uuid);
            let roots = self
                .database
                .list_library_roots(&library.id)
                .await
                .map_err(|err| HexError::Other(format!("list Lux library roots failed: {err}")))?;
            for root in roots {
                roots_out.push((
                    library_id,
                    root.id,
                    normalize_lexical_path(&root.canonical_path),
                    normalize_lexical_path(&root.display_path),
                ));
            }
        }
        Ok(roots_out)
    }
}

#[async_trait]
impl InProcessScanTrigger for LuxScanBridge {
    async fn trigger_paths(
        &self,
        created_or_modified: &[String],
        deleted: &[String],
    ) -> HexResult<()> {
        let roots = self.resolve_enabled_roots().await?;
        if roots.is_empty() {
            return Ok(());
        }

        let mut per_library: BTreeMap<String, (LibraryId, Vec<IncrementalScanChange>)> =
            BTreeMap::new();

        for (raw_path, kind) in created_or_modified
            .iter()
            .map(|p| (p.as_str(), ChangeKind::Modify))
            .chain(deleted.iter().map(|p| (p.as_str(), ChangeKind::Remove)))
        {
            let normalized = normalize_lexical_path(raw_path);
            if normalized.is_empty() {
                continue;
            }
            if let Some((library_id, root_id, relative_path)) =
                match_longest_root(&roots, &normalized)
            {
                let entry = per_library
                    .entry(library_id.to_string())
                    .or_insert_with(|| (library_id, Vec::new()));
                entry.1.push(IncrementalScanChange {
                    root_id,
                    relative_path,
                    kind,
                });
            }
        }

        for (_lib_key, (library_id, changes)) in per_library {
            if changes.is_empty() {
                continue;
            }
            if let Err(err) = self
                .scan_jobs
                .enqueue_incremental_changes(library_id, changes)
                .await
            {
                tracing::warn!(
                    library_id = %library_id,
                    error = %err,
                    "embedded Hexgate incremental scan enqueue failed"
                );
            }
        }
        Ok(())
    }

    async fn trigger_full(&self, library_id: Option<&str>) -> HexResult<()> {
        let libraries = self
            .database
            .list_libraries()
            .await
            .map_err(|err| HexError::Other(format!("list Lux libraries failed: {err}")))?;
        for library in libraries {
            if !library.is_enabled {
                continue;
            }
            if let Some(target_id) = library_id
                && !target_id.trim().is_empty()
                && library.id != target_id.trim()
            {
                continue;
            }
            let Ok(library_uuid) = Uuid::parse_str(&library.id) else {
                continue;
            };
            let lib_id = LibraryId::from(library_uuid);
            if let Err(err) = self.scan_jobs.create_library_root_scan_job(lib_id).await {
                tracing::warn!(
                    library_id = %lib_id,
                    error = %err,
                    "embedded Hexgate full library scan enqueue failed"
                );
            }
        }
        Ok(())
    }
}

fn normalize_lexical_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return String::new();
    }
    let is_abs = trimmed.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for component in Path::new(&trimmed).components() {
        match component {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            Component::Normal(segment) => {
                if let Some(text) = segment.to_str()
                    && !text.is_empty()
                {
                    parts.push(text);
                }
            }
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

fn relative_under_root(root: &str, path: &str) -> Option<String> {
    if root.is_empty() {
        return None;
    }
    if path == root {
        return Some(".".to_owned());
    }
    if root == "/" {
        return path
            .strip_prefix('/')
            .filter(|rel| !rel.is_empty())
            .map(str::to_owned);
    }
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rel| !rel.is_empty())
        .map(str::to_owned)
}

fn match_longest_root(
    roots: &[(LibraryId, String, String, String)],
    normalized_path: &str,
) -> Option<(LibraryId, String, String)> {
    let mut best: Option<(usize, LibraryId, String, String)> = None;
    for (library_id, root_id, canonical_root, display_root) in roots {
        for candidate_root in [canonical_root.as_str(), display_root.as_str()] {
            if let Some(relative_path) = relative_under_root(candidate_root, normalized_path) {
                let score = candidate_root.len();
                if best.as_ref().is_none_or(|(best_len, ..)| score > *best_len) {
                    best = Some((score, *library_id, root_id.clone(), relative_path));
                }
            }
        }
    }
    best.map(|(_, library_id, root_id, relative_path)| (library_id, root_id, relative_path))
}

// =============================================================================
// Bridge 3: Hexgate Subscription Reconciliation -> Direct Lux `media_items` SQL
// =============================================================================

/// Direct SQL implementation of [`EmbyLibraryLookup`] querying Lux's `media_items` catalog so
/// Hexgate subscription deduplication never needs `emby_shadow_episodes` HTTP sync.
#[derive(Clone)]
pub(crate) struct LuxLibraryLookup {
    database: Database,
}

impl LuxLibraryLookup {
    pub(crate) fn new(database: Database) -> Self {
        Self { database }
    }
}

#[async_trait]
impl EmbyLibraryLookup for LuxLibraryLookup {
    async fn movie_in_emby_library(&self, tmdb_id: i64) -> HexResult<bool> {
        Ok(self.find_movie_in_emby(tmdb_id, "").await?.is_some())
    }

    async fn find_movie_in_emby(
        &self,
        tmdb_id: i64,
        imdb_id: &str,
    ) -> HexResult<Option<String>> {
        self.database
            .find_active_movie_path_by_provider_ids(tmdb_id, imdb_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux movie lookup failed: {err}")))
    }

    async fn tv_episodes_in_emby(
        &self,
        tmdb_id: i64,
    ) -> HexResult<Option<HashMap<(i64, i64), String>>> {
        let map = self
            .database
            .list_active_tv_episodes_by_tmdb(tmdb_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux TV episode lookup failed: {err}")))?;
        Ok(Some(map))
    }
}

// =============================================================================
// Bridge 5: MediaSegments <-> Lux `media_chapters` & Playback Event Forwarding
// =============================================================================

/// Emby/Jellyfin compatible `MediaSegmentDto` payload returned by `GET /MediaSegments/{item_id}`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct EmbyMediaSegmentDto {
    pub(crate) id: String,
    pub(crate) item_id: String,
    #[serde(rename = "Type")]
    pub(crate) segment_type: String,
    pub(crate) start_ticks: i64,
    pub(crate) end_ticks: i64,
}

#[derive(Clone)]
pub(crate) struct LuxSegmentsBridge {
    database: Database,
    hexgate: Option<EmbeddedHexgateHandle>,
}

impl LuxSegmentsBridge {
    pub(crate) fn new(database: Database, hexgate: Option<EmbeddedHexgateHandle>) -> Self {
        Self { database, hexgate }
    }

    /// Converts Hexgate [`MediaSegmentRow`] entries into Lux `media_chapters` rows under
    /// `provider_id = "hexgate"` so Lux's native chapter API and Emby `/MediaSegments/{id}` share
    /// the exact same persisted markers.
    pub(crate) async fn sync_segments_to_lux_chapters(
        &self,
        source_id: &str,
        segments: &[MediaSegmentRow],
    ) -> Result<usize, StorageError> {
        let markers = hexgate_segments_to_lux_markers(segments);
        if markers.is_empty() {
            return Ok(0);
        }
        let count = markers.len();
        self.database
            .replace_detected_media_chapters(source_id, HEXGATE_CHAPTER_PROVIDER_ID, &[], &markers)
            .await?;
        Ok(count)
    }

    /// Resolves Emby/Jellyfin `/MediaSegments/{item_id}` entries from Lux's `media_chapters`,
    /// falling back to embedded Hexgate `media_segments` cache (and persisting them into
    /// `media_chapters`) when Lux has no markers yet.
    pub(crate) async fn resolve_emby_media_segments(
        &self,
        item_id: &str,
    ) -> Result<Vec<EmbyMediaSegmentDto>, StorageError> {
        let Some(ctx) = self.database.load_item_segment_context(item_id).await? else {
            return Ok(Vec::new());
        };
        let Some(source_id) = ctx.default_source_id.as_deref() else {
            return Ok(Vec::new());
        };

        let existing = self.database.list_media_chapter_segments(source_id).await?;
        if !existing.is_empty() {
            return Ok(lux_chapters_to_emby_segments(
                &ctx.item_id,
                ctx.runtime_ticks,
                &existing,
            ));
        }

        let Some(hexgate) = self.hexgate.as_ref() else {
            return Ok(Vec::new());
        };
        let hex_segments = lookup_hexgate_cached_segments(hexgate, &ctx).await;
        if hex_segments.is_empty() {
            return Ok(Vec::new());
        }

        let _ = self
            .sync_segments_to_lux_chapters(source_id, &hex_segments)
            .await;

        let synced = self.database.list_media_chapter_segments(source_id).await?;
        if !synced.is_empty() {
            return Ok(lux_chapters_to_emby_segments(
                &ctx.item_id,
                ctx.runtime_ticks,
                &synced,
            ));
        }
        Ok(hexgate_segments_to_emby_dtos(&ctx.item_id, &hex_segments))
    }
}

async fn lookup_hexgate_cached_segments(
    hexgate: &EmbeddedHexgateHandle,
    ctx: &crate::storage::StoredItemSegmentContext,
) -> Vec<MediaSegmentRow> {
    let store = &hexgate.state().store;
    if let Ok(rows) = store.get_media_segments(&ctx.item_id).await
        && !rows.is_empty()
    {
        return rows;
    }
    let normalized_id = ctx.item_id.replace('-', "");
    if normalized_id != ctx.item_id
        && let Ok(rows) = store.get_media_segments(&normalized_id).await
        && !rows.is_empty()
    {
        return rows;
    }
    if let (Some(season), Some(episode)) = (ctx.season_number, ctx.episode_number) {
        let tmdb_id = extract_tmdb_id(ctx.series_provider_ids_json.as_deref())
            .or_else(|| extract_tmdb_id(ctx.provider_ids_json.as_deref()))
            .unwrap_or(0);
        if tmdb_id > 0
            && let Ok(rows) = store
                .get_media_segments_by_tmdb_episode(tmdb_id, season, episode)
                .await
            && !rows.is_empty()
        {
            return rows;
        }
    }
    Vec::new()
}

fn extract_tmdb_id(provider_ids_json: Option<&str>) -> Option<i64> {
    let raw = provider_ids_json?;
    let serde_json::Value::Object(map) = serde_json::from_str::<serde_json::Value>(raw).ok()?
    else {
        return None;
    };
    for (key, value) in map {
        if key.eq_ignore_ascii_case("tmdb") {
            if let Some(num) = value.as_i64()
                && num > 0
            {
                return Some(num);
            }
            if let Some(text) = value.as_str()
                && let Ok(parsed) = text.trim().parse::<i64>()
                && parsed > 0
            {
                return Some(parsed);
            }
        }
    }
    None
}

fn hexgate_segments_to_lux_markers(segments: &[MediaSegmentRow]) -> Vec<NewMediaChapterMarker> {
    let mut markers = Vec::new();
    let mut chapter_index: i64 = 0;

    let mut intro_added = false;
    let mut credits_added = false;

    for seg in segments {
        if seg.end_ms <= seg.start_ms || seg.start_ms < 0 {
            continue;
        }
        let kind = seg.segment_type.trim().to_ascii_lowercase();
        let confidence = seg.confidence.clamp(0.0, 1.0);
        let confidence = if confidence <= 0.0 { 0.9 } else { confidence };

        if (kind == "intro" || kind == "introstart") && !intro_added {
            markers.push(NewMediaChapterMarker {
                start_position_ticks: seg.start_ms.saturating_mul(TICKS_PER_MILLISECOND),
                name: Some("Intro Start".to_owned()),
                marker_type: "INTRO_START".to_owned(),
                chapter_index,
                confidence,
            });
            chapter_index += 1;
            markers.push(NewMediaChapterMarker {
                start_position_ticks: seg.end_ms.saturating_mul(TICKS_PER_MILLISECOND),
                name: Some("Intro End".to_owned()),
                marker_type: "INTRO_END".to_owned(),
                chapter_index,
                confidence,
            });
            chapter_index += 1;
            intro_added = true;
        } else if (kind == "outro" || kind == "credits" || kind == "creditsstart")
            && !credits_added
        {
            markers.push(NewMediaChapterMarker {
                start_position_ticks: seg.start_ms.saturating_mul(TICKS_PER_MILLISECOND),
                name: Some("Credits Start".to_owned()),
                marker_type: "CREDITS_START".to_owned(),
                chapter_index,
                confidence,
            });
            chapter_index += 1;
            credits_added = true;
        }
    }
    markers
}

fn hexgate_segments_to_emby_dtos(
    item_id: &str,
    segments: &[MediaSegmentRow],
) -> Vec<EmbyMediaSegmentDto> {
    segments
        .iter()
        .enumerate()
        .filter(|(_, seg)| seg.end_ms > seg.start_ms && seg.start_ms >= 0)
        .map(|(idx, seg)| {
            let segment_type = match seg.segment_type.trim().to_ascii_lowercase().as_str() {
                "intro" | "introstart" => "Intro".to_owned(),
                "outro" | "credits" | "creditsstart" => "Outro".to_owned(),
                "recap" => "Recap".to_owned(),
                "preview" => "Preview".to_owned(),
                _ => "Commercial".to_owned(),
            };
            EmbyMediaSegmentDto {
                id: format!("{item_id}:hex:{idx}"),
                item_id: item_id.to_owned(),
                segment_type,
                start_ticks: seg.start_ms.saturating_mul(TICKS_PER_MILLISECOND),
                end_ticks: seg.end_ms.saturating_mul(TICKS_PER_MILLISECOND),
            }
        })
        .collect()
}

fn lux_chapters_to_emby_segments(
    item_id: &str,
    runtime_ticks: Option<i64>,
    chapters: &[StoredMediaChapterSegment],
) -> Vec<EmbyMediaSegmentDto> {
    let mut out = Vec::new();
    let mut intro_start: Option<i64> = None;
    let mut intro_end: Option<i64> = None;
    let mut credits_start: Option<i64> = None;

    for ch in chapters {
        match ch.marker_type.as_str() {
            "INTRO_START" => {
                intro_start.get_or_insert(ch.start_position_ticks);
            }
            "INTRO_END" => {
                if intro_start.is_some_and(|start| ch.start_position_ticks > start) {
                    intro_end.get_or_insert(ch.start_position_ticks);
                }
            }
            "CREDITS_START" => {
                credits_start.get_or_insert(ch.start_position_ticks);
            }
            _ => {}
        }
    }

    if let (Some(start), Some(end)) = (intro_start, intro_end)
        && end > start
    {
        out.push(EmbyMediaSegmentDto {
            id: format!("{item_id}:intro"),
            item_id: item_id.to_owned(),
            segment_type: "Intro".to_owned(),
            start_ticks: start,
            end_ticks: end,
        });
    }
    if let Some(start) = credits_start {
        let end = runtime_ticks
            .filter(|&dur| dur > start)
            .unwrap_or_else(|| start.saturating_add(120 * 10_000_000));
        out.push(EmbyMediaSegmentDto {
            id: format!("{item_id}:outro"),
            item_id: item_id.to_owned(),
            segment_type: "Outro".to_owned(),
            start_ticks: start,
            end_ticks: end,
        });
    }
    out
}

/// Forwards a Lux playback start event into Hexgate's `playback_stats` table (best-effort,
/// non-fatal) so Hexgate's playback dashboard and calendar reflect native Lux playback.
pub(crate) async fn record_lux_playback_event_to_hexgate(
    hexgate: &EmbeddedHexgateHandle,
    user_id: &str,
    item_id: &str,
    play_session_id: &str,
    client_ip: &str,
    state_name: &str,
) {
    if state_name != "PLAYING" {
        return;
    }
    let event = PlaybackStatEvent {
        at: None,
        source: "lux".to_owned(),
        session_id: play_session_id.to_owned(),
        user_id: user_id.to_owned(),
        item_id: item_id.to_owned(),
        media_key: format!("lux:{item_id}"),
        client_ip: client_ip.to_owned(),
        ttl_seconds: None,
    };
    if let Err(err) = hexgate.state().store.record_playback_stat(&event).await {
        tracing::debug!(
            item_id = %item_id,
            error = %err,
            "best-effort Hexgate playback stat forwarding failed"
        );
    }
}
