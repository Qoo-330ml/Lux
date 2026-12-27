//! Bridge 3: MediaSegments <-> Lux `media_chapters` & Emby `/MediaSegments/{id}`.

use async_trait::async_trait;
use hexgate_core::{
    HexError, HostMediaSegmentMarker, HostSegmentsSyncCallback, Result as HexResult,
};
use hexgate_db::MediaSegmentRow;
use serde::Serialize;

use super::catalog::extract_provider_i64;
use crate::{
    application::hexgate::EmbeddedHexgateHandle,
    storage::{Database, NewMediaChapterMarker, StorageError, StoredMediaChapterSegment},
};

const HEXGATE_CHAPTER_PROVIDER_ID: &str = "hexgate";
const TICKS_PER_MILLISECOND: i64 = 10_000;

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

    /// Enqueues a Lux episode into Hexgate's `segment_backfill_queue` so IntroDB / TheIntroDB
    /// markers are fetched asynchronously and written back into Lux's `media_chapters`.
    pub(crate) async fn enqueue_episode_for_backfill(&self, item_id: &str, reason: &str) {
        let Some(hexgate) = self.hexgate.as_ref() else {
            return;
        };
        let Ok(Some(ctx)) = self.database.load_item_segment_context(item_id).await else {
            return;
        };
        if !ctx.item_type.eq_ignore_ascii_case("EPISODE") {
            return;
        }
        let tmdb_id = extract_provider_i64(ctx.series_provider_ids_json.as_deref(), "tmdb")
            .or_else(|| extract_provider_i64(ctx.provider_ids_json.as_deref(), "tmdb"))
            .unwrap_or(0);
        let imdb_id =
            super::catalog::extract_provider_str(ctx.series_provider_ids_json.as_deref(), "imdb")
                .or_else(|| {
                    super::catalog::extract_provider_str(ctx.provider_ids_json.as_deref(), "imdb")
                })
                .unwrap_or_default();
        if tmdb_id <= 0 && imdb_id.is_empty() {
            return;
        }
        let Some(season) = ctx.season_number.filter(|&s| s > 0) else {
            return;
        };
        let Some(episode) = ctx.episode_number.filter(|&e| e > 0) else {
            return;
        };
        let mut meta = hexgate_server::hexgate_services::mediasegments::SegmentItemMeta {
            item_id: ctx.item_id.clone(),
            item_type: "Episode".to_owned(),
            series_id: ctx.series_id.clone().unwrap_or_default(),
            series_key: String::new(),
            series_name: ctx.series_name.clone().unwrap_or_default(),
            episode_name: ctx.title.clone(),
            imdb_id,
            tmdb_id,
            tvdb_id: 0,
            season_number: season,
            episode_number: episode,
            run_time_ms: ctx
                .runtime_ticks
                .map(|t| t / TICKS_PER_MILLISECOND)
                .unwrap_or(0),
        };
        meta.series_key = meta.canonical_series_key();
        if let Err(err) = hexgate
            .state()
            .services
            .segments
            .enqueue_backfill(&meta, reason, 5, false)
            .await
        {
            tracing::debug!(
                item_id = %item_id,
                error = %err,
                "best-effort Hexgate segment backfill enqueue failed"
            );
        }
    }
}

/// Best-effort helper for Lux metadata/ingest call sites to queue an episode for Hexgate segment
/// backfill without building a full bridge struct.
pub(crate) async fn enqueue_episode_for_segment_backfill(
    hexgate: &EmbeddedHexgateHandle,
    database: &Database,
    item_id: &str,
    reason: &str,
) {
    LuxSegmentsBridge::new(database.clone(), Some(hexgate.clone()))
        .enqueue_episode_for_backfill(item_id, reason)
        .await;
}

#[async_trait]
impl HostSegmentsSyncCallback for LuxSegmentsBridge {
    async fn on_segments_saved(
        &self,
        item_id: Option<&str>,
        _tmdb_id: i64,
        _season_number: Option<i32>,
        _episode_number: Option<i32>,
        segments: &[HostMediaSegmentMarker],
    ) -> HexResult<usize> {
        let Some(item_id) = item_id.map(str::trim).filter(|id| !id.is_empty()) else {
            return Ok(0);
        };
        let Some(ctx) = self
            .database
            .load_item_segment_context(item_id)
            .await
            .map_err(|err| {
                HexError::Other(format!("load Lux item segment context failed: {err}"))
            })?
        else {
            return Ok(0);
        };
        let Some(source_id) = ctx.default_source_id.as_deref() else {
            return Ok(0);
        };
        let markers = host_markers_to_lux_markers(segments);
        if markers.is_empty() {
            return Ok(0);
        }
        let count = markers.len();
        self.database
            .replace_detected_media_chapters(source_id, HEXGATE_CHAPTER_PROVIDER_ID, &[], &markers)
            .await
            .map_err(|err| {
                HexError::Other(format!(
                    "sync Hexgate segments to Lux chapters failed: {err}"
                ))
            })?;
        Ok(count)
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
        let tmdb_id = extract_provider_i64(ctx.series_provider_ids_json.as_deref(), "tmdb")
            .or_else(|| extract_provider_i64(ctx.provider_ids_json.as_deref(), "tmdb"))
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

fn host_markers_to_lux_markers(segments: &[HostMediaSegmentMarker]) -> Vec<NewMediaChapterMarker> {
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
        } else if (kind == "outro" || kind == "credits" || kind == "creditsstart") && !credits_added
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

fn hexgate_segments_to_lux_markers(segments: &[MediaSegmentRow]) -> Vec<NewMediaChapterMarker> {
    let host_markers: Vec<HostMediaSegmentMarker> = segments
        .iter()
        .map(|seg| HostMediaSegmentMarker {
            segment_type: seg.segment_type.clone(),
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            confidence: seg.confidence,
        })
        .collect();
    host_markers_to_lux_markers(&host_markers)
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
