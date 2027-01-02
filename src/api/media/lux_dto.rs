use std::borrow::Cow;

use serde::ser::SerializeSeq;

use super::*;

pub(in super::super) fn lux_page_params(query: &LuxPageQuery) -> Result<(i64, i64), &'static str> {
    page_params(query.page, query.page_size)
}

pub(in super::super) fn metadata_page_params(
    query: &MetadataCandidateQuery,
) -> Result<(i64, i64), &'static str> {
    page_params(query.page, query.page_size)
}

pub(in super::super) fn page_params(
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<(i64, i64), &'static str> {
    let page = page.unwrap_or(1);
    let page_size = page_size.unwrap_or(50);
    if page < 1 || !(1..=100).contains(&page_size) {
        return Err("分页参数无效");
    }
    let offset = (page - 1)
        .checked_mul(page_size)
        .ok_or("分页参数超出范围")?;
    Ok((offset, page_size))
}

#[derive(Default)]
pub(in super::super) struct LuxCatalogProjectionState {
    pub(in super::super) user_states: HashMap<String, crate::storage::StoredUserItemState>,
    pub(in super::super) pending_item_ids: HashSet<String>,
    pub(in super::super) local_metadata_pending_item_ids: HashSet<String>,
}

impl LuxCatalogProjectionState {
    pub(in super::super) fn user_state(
        &self,
        item_id: &str,
    ) -> Option<&crate::storage::StoredUserItemState> {
        self.user_states.get(item_id)
    }

    pub(in super::super) fn metadata_pending(&self, item_id: &str) -> bool {
        self.pending_item_ids.contains(item_id)
    }

    pub(in super::super) fn local_metadata_pending(&self, item_id: &str) -> bool {
        self.local_metadata_pending_item_ids.contains(item_id)
    }
}

async fn load_lux_catalog_projection_state_by_ids(
    catalog: &CatalogService,
    user_id: &str,
    item_ids: &[String],
) -> Result<LuxCatalogProjectionState, StorageError> {
    if item_ids.is_empty() {
        return Ok(LuxCatalogProjectionState::default());
    }
    let (user_states, pending_item_ids, local_metadata_pending_item_ids) = catalog
        .load_user_item_projection_state(user_id, item_ids)
        .await?;
    Ok(LuxCatalogProjectionState {
        user_states,
        pending_item_ids,
        local_metadata_pending_item_ids,
    })
}

pub(in super::super) async fn load_lux_catalog_projection_state(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
) -> Result<LuxCatalogProjectionState, StorageError> {
    if items.is_empty() {
        return Ok(LuxCatalogProjectionState::default());
    }
    let mut item_ids = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for item in items {
        if seen.insert(item.id.as_str()) {
            item_ids.push(item.id.clone());
        }
    }
    load_lux_catalog_projection_state_by_ids(catalog, user_id, &item_ids).await
}

pub(in super::super) async fn load_lux_catalog_projection_state_for_refs(
    catalog: &CatalogService,
    user_id: &str,
    items: &[&CatalogItem],
) -> Result<LuxCatalogProjectionState, StorageError> {
    if items.is_empty() {
        return Ok(LuxCatalogProjectionState::default());
    }
    let mut item_ids = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for &item in items {
        if seen.insert(item.id.as_str()) {
            item_ids.push(item.id.clone());
        }
    }
    load_lux_catalog_projection_state_by_ids(catalog, user_id, &item_ids).await
}

pub(in super::super) const MAX_LUX_CHAPTERS_PER_SOURCE: usize = 1_000;

pub(in super::super) fn lux_chapter_marker_rank(marker_type: &str) -> u8 {
    match marker_type {
        "INTRO_START" => 0,
        "INTRO_END" => 1,
        "CREDITS_START" => 2,
        _ => 99,
    }
}

fn compare_lux_chapters(
    left: &crate::application::catalog::CatalogChapter,
    right: &crate::application::catalog::CatalogChapter,
) -> std::cmp::Ordering {
    left.start_position_ticks
        .cmp(&right.start_position_ticks)
        .then_with(|| {
            lux_chapter_marker_rank(&left.marker_type)
                .cmp(&lux_chapter_marker_rank(&right.marker_type))
        })
        .then(left.chapter_index.cmp(&right.chapter_index))
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxUserDataView {
    is_favorite: bool,
    is_played: bool,
    last_played_at: Option<i64>,
    play_count: i64,
    position_ticks: i64,
}

impl LuxUserDataView {
    pub(in super::super) fn new(state: Option<&crate::storage::StoredUserItemState>) -> Self {
        Self {
            is_favorite: state.map(|value| value.is_favorite).unwrap_or(false),
            is_played: state.map(|value| value.is_played).unwrap_or(false),
            last_played_at: state.and_then(|value| value.last_played_at),
            play_count: state.map(|value| value.play_count).unwrap_or_default(),
            position_ticks: state.map(|value| value.position_ticks).unwrap_or_default(),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxCardUserDataView {
    #[serde(skip_serializing_if = "Option::is_none")]
    is_favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_played: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_played_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    play_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_ticks: Option<i64>,
}

impl LuxCardUserDataView {
    pub(in super::super) fn new(state: Option<&crate::storage::StoredUserItemState>) -> Self {
        let Some(state) = state else {
            return Self {
                is_favorite: None,
                is_played: None,
                last_played_at: None,
                play_count: None,
                position_ticks: None,
            };
        };
        Self {
            is_favorite: state.is_favorite.then_some(true),
            is_played: state.is_played.then_some(true),
            last_played_at: state.last_played_at,
            play_count: (state.play_count != 0).then_some(state.play_count),
            position_ticks: (state.position_ticks != 0).then_some(state.position_ticks),
        }
    }
}

#[derive(Serialize)]
struct LuxCatalogImageTagsView<'a> {
    fanart: Option<&'a str>,
    logo: Option<&'a str>,
    poster: Option<&'a str>,
    thumb: Option<&'a str>,
}

impl<'a> LuxCatalogImageTagsView<'a> {
    fn from_item(item: &'a CatalogItem) -> Self {
        Self {
            fanart: item.fanart_image_tag.as_deref(),
            logo: item.logo_image_tag.as_deref(),
            poster: item.poster_image_tag.as_deref(),
            thumb: item.thumb_image_tag.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct LuxCatalogCardImageTagsView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    fanart: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poster: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thumb: Option<&'a str>,
}

impl<'a> LuxCatalogCardImageTagsView<'a> {
    fn from_item(item: &'a CatalogItem) -> Option<Self> {
        let view = Self {
            fanart: item.fanart_image_tag.as_deref(),
            logo: item.logo_image_tag.as_deref(),
            poster: item.poster_image_tag.as_deref(),
            thumb: item.thumb_image_tag.as_deref(),
        };
        (view.fanart.is_some()
            || view.logo.is_some()
            || view.poster.is_some()
            || view.thumb.is_some())
        .then_some(view)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxCatalogChapterView<'a> {
    chapter_index: i64,
    marker_type: &'a str,
    name: Option<&'a str>,
    start_position_ticks: i64,
}

impl<'a> LuxCatalogChapterView<'a> {
    pub(in super::super) fn new(chapter: &'a crate::application::catalog::CatalogChapter) -> Self {
        Self {
            chapter_index: chapter.chapter_index,
            marker_type: &chapter.marker_type,
            name: chapter.name.as_deref(),
            start_position_ticks: chapter.start_position_ticks,
        }
    }
}

struct LuxCatalogChaptersView<'a>(&'a [crate::application::catalog::CatalogChapter]);

impl Serialize for LuxCatalogChaptersView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if self.0.is_empty() {
            return serializer.serialize_seq(Some(0))?.end();
        }
        let all_valid = self
            .0
            .iter()
            .all(|chapter| chapter.start_position_ticks >= 0 && chapter.chapter_index >= 0);
        if all_valid
            && self
                .0
                .is_sorted_by(|left, right| compare_lux_chapters(left, right).is_le())
        {
            let count = self.0.len().min(MAX_LUX_CHAPTERS_PER_SOURCE);
            let mut seq = serializer.serialize_seq(Some(count))?;
            for chapter in self.0.iter().take(MAX_LUX_CHAPTERS_PER_SOURCE) {
                seq.serialize_element(&LuxCatalogChapterView::new(chapter))?;
            }
            return seq.end();
        }
        let mut chapters = self
            .0
            .iter()
            .filter(|chapter| chapter.start_position_ticks >= 0 && chapter.chapter_index >= 0)
            .collect::<Vec<_>>();
        chapters.sort_by(|left, right| compare_lux_chapters(left, right));
        let count = chapters.len().min(MAX_LUX_CHAPTERS_PER_SOURCE);
        let mut seq = serializer.serialize_seq(Some(count))?;
        for chapter in chapters.into_iter().take(MAX_LUX_CHAPTERS_PER_SOURCE) {
            seq.serialize_element(&LuxCatalogChapterView::new(chapter))?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxCatalogStreamView<'a> {
    codec: Option<&'a str>,
    details: &'a BTreeMap<String, Value>,
    index: i64,
    is_default: bool,
    is_external: bool,
    is_forced: bool,
    language: Option<&'a str>,
    title: Option<&'a str>,
    #[serde(rename = "type")]
    stream_type: &'a str,
}

impl<'a> LuxCatalogStreamView<'a> {
    fn new(stream: &'a crate::application::catalog::CatalogStream) -> Self {
        Self {
            codec: stream.codec.as_deref(),
            details: &stream.details,
            index: stream.index,
            is_default: stream.is_default,
            is_external: stream.is_external,
            is_forced: stream.is_forced,
            language: stream.language.as_deref(),
            title: stream.title.as_deref(),
            stream_type: &stream.stream_type,
        }
    }
}

struct LuxCatalogStreamsView<'a>(&'a [crate::application::catalog::CatalogStream]);

impl Serialize for LuxCatalogStreamsView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for stream in self.0 {
            seq.serialize_element(&LuxCatalogStreamView::new(stream))?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxCatalogSourceView<'a> {
    bitrate: Option<i64>,
    chapters: LuxCatalogChaptersView<'a>,
    container: Option<&'a str>,
    duration_ticks: Option<i64>,
    edition_name: Option<&'a str>,
    external_url: Option<&'a str>,
    id: &'a str,
    is_default: bool,
    part_index: Option<u32>,
    probe_status: &'a str,
    quality_label: Option<&'a str>,
    size: Option<i64>,
    source_kind: &'a str,
    streams: LuxCatalogStreamsView<'a>,
    version_key: String,
}

impl<'a> LuxCatalogSourceView<'a> {
    pub(in super::super) fn new(source: &'a CatalogSource) -> Self {
        Self {
            bitrate: source.bitrate,
            chapters: LuxCatalogChaptersView(&source.chapters),
            container: source.container.as_deref(),
            duration_ticks: source.duration_ticks,
            edition_name: source.edition_name.as_deref(),
            external_url: source.external_url.as_deref(),
            id: &source.id,
            is_default: source.is_default,
            part_index: source.part_index(),
            probe_status: &source.probe_status,
            quality_label: source.quality_label.as_deref(),
            size: source.size,
            source_kind: &source.source_kind,
            streams: LuxCatalogStreamsView(&source.streams),
            version_key: source.version_key(),
        }
    }
}

struct LuxCatalogSourcesView<'a>(&'a [CatalogSource]);

impl Serialize for LuxCatalogSourcesView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for source in self.0 {
            seq.serialize_element(&LuxCatalogSourceView::new(source))?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxCatalogItemWire<'a> {
    episode_count: Option<i64>,
    id: &'a str,
    image_tags: LuxCatalogImageTagsView<'a>,
    index_number: Option<i64>,
    item_type: &'a str,
    last_air_date: Option<&'a str>,
    library_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_metadata_pending: Option<bool>,
    media_sources: LuxCatalogSourcesView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata_pending: Option<bool>,
    original_language: Option<&'a str>,
    original_title: Option<&'a str>,
    overview: Option<&'a str>,
    parent_id: Option<&'a str>,
    parent_index_number: Option<i64>,
    premiere_date: Option<&'a str>,
    production_year: Option<i64>,
    provider_ids: Cow<'a, BTreeMap<String, String>>,
    rating: Option<f64>,
    rating_source: Option<&'a str>,
    runtime_ticks: Option<i64>,
    season_count: Option<i64>,
    series_id: Option<&'a str>,
    series_name: Option<&'a str>,
    sort_title: &'a str,
    status: Option<&'a str>,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_data: Option<LuxUserDataView>,
}

pub(in super::super) struct LuxCatalogItemView<'a> {
    item: &'a CatalogItem,
    user_data: Option<LuxUserDataView>,
    metadata_pending: Option<bool>,
    local_metadata_pending: Option<bool>,
    nfo: Option<&'a LocalNfoDetails>,
}

impl<'a> LuxCatalogItemView<'a> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in super::super) fn new(item: &'a CatalogItem) -> Self {
        Self {
            item,
            user_data: None,
            metadata_pending: None,
            local_metadata_pending: None,
            nfo: None,
        }
    }

    pub(in super::super) fn new_with_user_state(
        item: &'a CatalogItem,
        user_state: Option<&crate::storage::StoredUserItemState>,
    ) -> Self {
        Self {
            item,
            user_data: Some(LuxUserDataView::new(user_state)),
            metadata_pending: None,
            local_metadata_pending: None,
            nfo: None,
        }
    }

    pub(in super::super) fn new_for_list(
        item: &'a CatalogItem,
        user_state: Option<&crate::storage::StoredUserItemState>,
        metadata_pending: bool,
        local_metadata_pending: bool,
    ) -> Self {
        Self {
            item,
            user_data: Some(LuxUserDataView::new(user_state)),
            metadata_pending: Some(metadata_pending),
            local_metadata_pending: Some(local_metadata_pending),
            nfo: None,
        }
    }

    pub(in super::super) fn for_list(
        item: &'a CatalogItem,
        projection_state: &LuxCatalogProjectionState,
    ) -> Self {
        Self::new_for_list(
            item,
            projection_state.user_state(&item.id),
            projection_state.metadata_pending(&item.id),
            projection_state.local_metadata_pending(&item.id),
        )
    }

    pub(in super::super) fn with_nfo(mut self, nfo: Option<&'a LocalNfoDetails>) -> Self {
        self.nfo = nfo;
        self
    }
}

impl Serialize for LuxCatalogItemView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let item = self.item;
        let mut rating = item.rating;
        let mut rating_source = item.rating_source.as_deref();
        let mut premiere_date = item.premiere_date.as_deref();
        let mut status = item.status.as_deref();
        let mut original_language = item.original_language.as_deref();
        let mut last_air_date = item.last_air_date.as_deref();
        let mut runtime_ticks = item.runtime_ticks;
        let mut provider_ids = Cow::Borrowed(&item.provider_ids);

        if let Some(nfo) = self.nfo {
            if let Some(nfo_rating) = nfo.rating {
                rating = Some(nfo_rating);
                rating_source = Some("NFO");
            }
            if let Some(premiered) = nfo
                .premiered
                .as_deref()
                .or(nfo.release_date.as_deref())
                .or(nfo.aired.as_deref())
            {
                premiere_date = Some(premiered);
            }
            if let Some(nfo_status) = nfo.status.as_deref() {
                status = Some(nfo_status);
            }
            if let Some(language) = nfo.original_language.as_deref() {
                original_language = Some(language);
            }
            if let Some(nfo_last_air_date) = nfo.last_air_date.as_deref() {
                last_air_date = Some(nfo_last_air_date);
            }
            if let Some(runtime) = nfo.runtime {
                if let Some(ticks) = i64::from(runtime)
                    .checked_mul(60)
                    .and_then(|value| value.checked_mul(10_000_000))
                {
                    runtime_ticks = Some(ticks);
                }
            }
            if !nfo.provider_ids.is_empty() {
                let mut merged = item.provider_ids.clone();
                for (provider, id) in
                    crate::application::metadata::normalize_provider_ids(&nfo.provider_ids)
                {
                    merged.retain(|existing, _| !existing.eq_ignore_ascii_case(&provider));
                    merged.insert(provider, id);
                }
                provider_ids = Cow::Owned(merged);
            }
        }

        let wire = LuxCatalogItemWire {
            episode_count: item.episode_count,
            id: &item.id,
            image_tags: LuxCatalogImageTagsView::from_item(item),
            index_number: item.episode_number,
            item_type: &item.item_type,
            last_air_date,
            library_id: &item.library_id,
            local_metadata_pending: self.local_metadata_pending,
            media_sources: LuxCatalogSourcesView(&item.media_sources),
            metadata_pending: self.metadata_pending,
            original_language,
            original_title: item.original_title.as_deref(),
            overview: item.overview.as_deref(),
            parent_id: item.parent_id.as_deref(),
            parent_index_number: item.season_number,
            premiere_date,
            production_year: item.production_year,
            provider_ids,
            rating,
            rating_source,
            runtime_ticks,
            season_count: item.season_count,
            series_id: item.series_id.as_deref(),
            series_name: item.series_name.as_deref(),
            sort_title: &item.sort_title,
            status,
            title: &item.title,
            user_data: self.user_data,
        };
        wire.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxCatalogCardWire<'a> {
    added_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_duration_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    episode_count: Option<i64>,
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_tags: Option<LuxCatalogCardImageTagsView<'a>>,
    item_type: &'a str,
    library_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_metadata_pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata_pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    production_year: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rating: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    series_id: Option<&'a str>,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_data: Option<LuxCardUserDataView>,
}

pub(in super::super) struct LuxCatalogCardView<'a> {
    item: &'a CatalogItem,
    user_data: Option<LuxCardUserDataView>,
    metadata_pending: Option<bool>,
    local_metadata_pending: Option<bool>,
}

impl<'a> LuxCatalogCardView<'a> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in super::super) fn new(item: &'a CatalogItem) -> Self {
        Self {
            item,
            user_data: None,
            metadata_pending: None,
            local_metadata_pending: None,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in super::super) fn new_with_user_state(
        item: &'a CatalogItem,
        user_state: Option<&crate::storage::StoredUserItemState>,
    ) -> Self {
        Self {
            item,
            user_data: Some(LuxCardUserDataView::new(user_state)),
            metadata_pending: None,
            local_metadata_pending: None,
        }
    }

    pub(in super::super) fn new_for_list(
        item: &'a CatalogItem,
        user_state: Option<&crate::storage::StoredUserItemState>,
        metadata_pending: bool,
        local_metadata_pending: bool,
    ) -> Self {
        Self {
            item,
            user_data: Some(LuxCardUserDataView::new(user_state)),
            metadata_pending: Some(metadata_pending),
            local_metadata_pending: Some(local_metadata_pending),
        }
    }

    pub(in super::super) fn for_list(
        item: &'a CatalogItem,
        projection_state: &LuxCatalogProjectionState,
    ) -> Self {
        Self::new_for_list(
            item,
            projection_state.user_state(&item.id),
            projection_state.metadata_pending(&item.id),
            projection_state.local_metadata_pending(&item.id),
        )
    }
}

impl Serialize for LuxCatalogCardView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let item = self.item;
        let default_duration_ticks = item
            .media_sources
            .iter()
            .find(|source| source.is_default)
            .or_else(|| item.media_sources.first())
            .and_then(|source| source.duration_ticks);
        let wire = LuxCatalogCardWire {
            added_at: item.added_at,
            default_duration_ticks,
            episode_count: item.episode_count,
            id: &item.id,
            image_tags: LuxCatalogCardImageTagsView::from_item(item),
            item_type: &item.item_type,
            library_id: &item.library_id,
            local_metadata_pending: self.local_metadata_pending,
            metadata_pending: self.metadata_pending,
            parent_id: item.parent_id.as_deref(),
            production_year: item.production_year,
            rating: item.rating,
            runtime_ticks: item.runtime_ticks,
            series_id: item.series_id.as_deref(),
            title: &item.title,
            user_data: self.user_data,
        };
        wire.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(in super::super) enum LuxCatalogProjectedItemView<'a> {
    Full(LuxCatalogItemView<'a>),
    Card(LuxCatalogCardView<'a>),
}

impl<'a> LuxCatalogProjectedItemView<'a> {
    pub(in super::super) fn for_list(
        item: &'a CatalogItem,
        projection_state: &LuxCatalogProjectionState,
        projection: crate::application::catalog::CatalogItemProjection,
    ) -> Self {
        match projection {
            crate::application::catalog::CatalogItemProjection::Full => {
                Self::Full(LuxCatalogItemView::for_list(item, projection_state))
            }
            crate::application::catalog::CatalogItemProjection::Card => {
                Self::Card(LuxCatalogCardView::for_list(item, projection_state))
            }
        }
    }
}

pub(in super::super) struct LuxCatalogItemsListView<'a> {
    items: &'a [CatalogItem],
    projection_state: &'a LuxCatalogProjectionState,
    projection: crate::application::catalog::CatalogItemProjection,
}

impl<'a> LuxCatalogItemsListView<'a> {
    pub(in super::super) fn new(
        items: &'a [CatalogItem],
        projection_state: &'a LuxCatalogProjectionState,
        projection: crate::application::catalog::CatalogItemProjection,
    ) -> Self {
        Self {
            items,
            projection_state,
            projection,
        }
    }
}

impl Serialize for LuxCatalogItemsListView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for item in self.items {
            let view =
                LuxCatalogProjectedItemView::for_list(item, self.projection_state, self.projection);
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

pub(in super::super) struct LuxCatalogItemRefsListView<'a> {
    items: &'a [&'a CatalogItem],
    projection_state: &'a LuxCatalogProjectionState,
    projection: crate::application::catalog::CatalogItemProjection,
}

impl<'a> LuxCatalogItemRefsListView<'a> {
    pub(in super::super) fn new(
        items: &'a [&'a CatalogItem],
        projection_state: &'a LuxCatalogProjectionState,
        projection: crate::application::catalog::CatalogItemProjection,
    ) -> Self {
        Self {
            items,
            projection_state,
            projection,
        }
    }
}

impl Serialize for LuxCatalogItemRefsListView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for &item in self.items {
            let view =
                LuxCatalogProjectedItemView::for_list(item, self.projection_state, self.projection);
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxCatalogPageView<'a> {
    has_next: bool,
    items: LuxCatalogItemsListView<'a>,
    page: i64,
    page_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
}

impl<'a> LuxCatalogPageView<'a> {
    pub(in super::super) fn new(
        page: &'a CatalogPage,
        projection_state: &'a LuxCatalogProjectionState,
        projection: crate::application::catalog::CatalogItemProjection,
    ) -> Self {
        Self {
            has_next: page.has_next,
            items: LuxCatalogItemsListView::new(&page.items, projection_state, projection),
            page: page.offset / page.limit + 1,
            page_size: page.limit,
            total: page.total_included.then_some(page.total),
        }
    }
}

pub(in super::super) struct LuxCatalogItemsWithVirtualListView<'a> {
    items: &'a [CatalogItem],
    projection_state: &'a LuxCatalogProjectionState,
    projection: crate::application::catalog::CatalogItemProjection,
    virtual_items: &'a [Value],
}

impl Serialize for LuxCatalogItemsWithVirtualListView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq =
            serializer.serialize_seq(Some(self.items.len() + self.virtual_items.len()))?;
        for item in self.items {
            let view =
                LuxCatalogProjectedItemView::for_list(item, self.projection_state, self.projection);
            seq.serialize_element(&view)?;
        }
        for virtual_item in self.virtual_items {
            seq.serialize_element(virtual_item)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxCatalogPageWithVirtualItemsView<'a> {
    has_next: bool,
    items: LuxCatalogItemsWithVirtualListView<'a>,
    page: i64,
    page_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
}

impl<'a> LuxCatalogPageWithVirtualItemsView<'a> {
    pub(in super::super) fn new(
        page: &'a CatalogPage,
        projection_state: &'a LuxCatalogProjectionState,
        projection: crate::application::catalog::CatalogItemProjection,
        virtual_items: &'a [Value],
    ) -> Self {
        Self {
            has_next: page.has_next,
            items: LuxCatalogItemsWithVirtualListView {
                items: &page.items,
                projection_state,
                projection,
                virtual_items,
            },
            page: page.offset / page.limit + 1,
            page_size: page.limit,
            total: page
                .total_included
                .then_some(page.total + virtual_items.len() as i64),
        }
    }
}

pub(in super::super) async fn lux_catalog_page_with_virtual_items_response_for_user(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
    virtual_items: &[Value],
) -> Result<Response, StorageError> {
    if virtual_items.is_empty() {
        return lux_catalog_page_response_for_user(catalog, user_id, page).await;
    }
    let projection_state = load_lux_catalog_projection_state(catalog, user_id, &page.items).await?;
    Ok(Json(LuxCatalogPageWithVirtualItemsView::new(
        page,
        &projection_state,
        crate::application::catalog::CatalogItemProjection::Full,
        virtual_items,
    ))
    .into_response())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxGlobalCollectionCardView<'a, T: Serialize> {
    #[serde(flatten)]
    item: T,
    member_count: i64,
    poster_item_id: Option<&'a str>,
}

impl<'a, T: Serialize> LuxGlobalCollectionCardView<'a, T> {
    pub(in super::super) fn new(
        item: T,
        member_count: i64,
        poster_item_id: Option<&'a str>,
    ) -> Self {
        Self {
            item,
            member_count,
            poster_item_id,
        }
    }
}

pub(in super::super) struct LuxGlobalCollectionCardsListView<'a> {
    cards: &'a [crate::application::catalog::GlobalCollectionCard],
    projection_state: &'a LuxCatalogProjectionState,
    projection: crate::application::catalog::CatalogItemProjection,
}

impl<'a> LuxGlobalCollectionCardsListView<'a> {
    pub(in super::super) fn new(
        cards: &'a [crate::application::catalog::GlobalCollectionCard],
        projection_state: &'a LuxCatalogProjectionState,
        projection: crate::application::catalog::CatalogItemProjection,
    ) -> Self {
        Self {
            cards,
            projection_state,
            projection,
        }
    }
}

impl Serialize for LuxGlobalCollectionCardsListView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.cards.len()))?;
        for card in self.cards {
            let item = LuxCatalogProjectedItemView::for_list(
                &card.item,
                self.projection_state,
                self.projection,
            );
            let view = LuxGlobalCollectionCardView::new(
                item,
                card.member_count,
                card.poster_item_id.as_deref(),
            );
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxGlobalCollectionSourceVersionView<'a> {
    container: Option<&'a str>,
    edition_name: Option<&'a str>,
    id: &'a str,
    quality_label: Option<&'a str>,
}

impl<'a> LuxGlobalCollectionSourceVersionView<'a> {
    fn new(version: &'a crate::application::catalog::GlobalCollectionSourceVersion) -> Self {
        Self {
            container: version.container.as_deref(),
            edition_name: version.edition_name.as_deref(),
            id: &version.id,
            quality_label: version.quality_label.as_deref(),
        }
    }
}

struct LuxGlobalCollectionSourceVersionsView<'a>(
    &'a [crate::application::catalog::GlobalCollectionSourceVersion],
);

impl Serialize for LuxGlobalCollectionSourceVersionsView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for version in self.0 {
            seq.serialize_element(&LuxGlobalCollectionSourceVersionView::new(version))?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxGlobalCollectionSourceCopyView<'a> {
    item_id: &'a str,
    library_id: &'a str,
    library_name: &'a str,
    poster_image_tag: Option<&'a str>,
    title: &'a str,
    versions: LuxGlobalCollectionSourceVersionsView<'a>,
}

impl<'a> LuxGlobalCollectionSourceCopyView<'a> {
    pub(in super::super) fn new(
        source: &'a crate::application::catalog::GlobalCollectionSourceCopy,
    ) -> Self {
        Self {
            item_id: &source.item_id,
            library_id: &source.library_id,
            library_name: &source.library_name,
            poster_image_tag: source.poster_image_tag.as_deref(),
            title: &source.title,
            versions: LuxGlobalCollectionSourceVersionsView(&source.versions),
        }
    }
}

pub(in super::super) struct LuxGlobalCollectionSourceCopiesView<'a>(
    &'a [crate::application::catalog::GlobalCollectionSourceCopy],
);

impl<'a> LuxGlobalCollectionSourceCopiesView<'a> {
    pub(in super::super) fn new(
        sources: &'a [crate::application::catalog::GlobalCollectionSourceCopy],
    ) -> Self {
        Self(sources)
    }
}

impl Serialize for LuxGlobalCollectionSourceCopiesView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for source in self.0 {
            seq.serialize_element(&LuxGlobalCollectionSourceCopyView::new(source))?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxItemDetailView<'a> {
    #[serde(flatten)]
    item: LuxCatalogItemView<'a>,
    actors: &'a [crate::application::people::ActorView],
    added_at: i64,
    nfo: Option<&'a LocalNfoDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<Option<&'a str>>,
}

impl<'a> LuxItemDetailView<'a> {
    pub(in super::super) fn new(
        item: &'a CatalogItem,
        user_state: Option<&crate::storage::StoredUserItemState>,
        metadata_pending: bool,
        local_metadata_pending: bool,
        actors: &'a [crate::application::people::ActorView],
        nfo: Option<&'a LocalNfoDetails>,
    ) -> Self {
        Self {
            item: LuxCatalogItemView::new_for_list(
                item,
                user_state,
                metadata_pending,
                local_metadata_pending,
            )
            .with_nfo(nfo),
            actors,
            added_at: item.added_at,
            nfo,
            path: None,
        }
    }

    pub(in super::super) fn with_path(mut self, path: Option<&'a str>) -> Self {
        self.path = Some(path);
        self
    }
}

pub(in super::super) async fn lux_catalog_page_response_for_user(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
) -> Result<Response, StorageError> {
    lux_catalog_page_response_for_user_with_projection(
        catalog,
        user_id,
        page,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

pub(in super::super) async fn lux_catalog_page_response_for_user_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Response, StorageError> {
    let projection_state = load_lux_catalog_projection_state(catalog, user_id, &page.items).await?;
    let view = LuxCatalogPageView::new(page, &projection_state, projection);
    Ok(Json(view).into_response())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) async fn lux_catalog_items_json_for_user(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
) -> Result<Vec<Value>, StorageError> {
    lux_catalog_items_json_for_user_with_projection(
        catalog,
        user_id,
        items,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) async fn lux_catalog_items_json_for_user_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Vec<Value>, StorageError> {
    let values =
        lux_catalog_item_values_by_id_with_projection(catalog, user_id, items, projection).await?;
    Ok(lux_catalog_items_from_values(items, &values))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) async fn lux_catalog_item_values_by_id(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
) -> Result<HashMap<String, Value>, StorageError> {
    lux_catalog_item_values_by_id_with_projection(
        catalog,
        user_id,
        items,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) async fn lux_catalog_item_values_by_id_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<HashMap<String, Value>, StorageError> {
    let projection_state = load_lux_catalog_projection_state(catalog, user_id, items).await?;
    Ok(items
        .iter()
        .map(|item| {
            let view = LuxCatalogProjectedItemView::for_list(item, &projection_state, projection);
            (
                item.id.clone(),
                serde_json::to_value(view).unwrap_or(Value::Null),
            )
        })
        .collect())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_items_from_values(
    items: &[CatalogItem],
    values: &HashMap<String, Value>,
) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| values.get(&item.id).cloned())
        .collect()
}

pub(in super::super) async fn lux_catalog_page_json_for_user(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
) -> Result<Value, StorageError> {
    lux_catalog_page_json_for_user_with_projection(
        catalog,
        user_id,
        page,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

pub(in super::super) async fn lux_catalog_page_json_for_user_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Value, StorageError> {
    let projection_state = load_lux_catalog_projection_state(catalog, user_id, &page.items).await?;
    let view = LuxCatalogPageView::new(page, &projection_state, projection);
    Ok(serde_json::to_value(view).unwrap_or(Value::Null))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_item_json(item: &CatalogItem) -> Value {
    serde_json::to_value(LuxCatalogItemView::new(item)).unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn add_global_collection_card_fields(
    value: &mut Value,
    member_count: i64,
    poster_item_id: Option<&str>,
) {
    if let Value::Object(object) = value {
        object.insert("memberCount".to_owned(), json!(member_count));
        object.insert("posterItemId".to_owned(), json!(poster_item_id));
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn lux_global_collection_source_copy_json(
    source: &crate::application::catalog::GlobalCollectionSourceCopy,
) -> Value {
    serde_json::to_value(LuxGlobalCollectionSourceCopyView::new(source)).unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_item_json_with_user_state(
    item: &CatalogItem,
    user_state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    serde_json::to_value(LuxCatalogItemView::new_with_user_state(item, user_state))
        .unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_card_json(item: &CatalogItem) -> Value {
    serde_json::to_value(LuxCatalogCardView::new(item)).unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_card_json_with_user_state(
    item: &CatalogItem,
    user_state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    serde_json::to_value(LuxCatalogCardView::new_with_user_state(item, user_state))
        .unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn apply_local_nfo_details(
    object: &mut serde_json::Map<String, Value>,
    nfo: &LocalNfoDetails,
) {
    if let Some(rating) = nfo.rating {
        object.insert("rating".to_owned(), json!(rating));
        object.insert("ratingSource".to_owned(), json!("NFO"));
    }
    if let Some(premiered) = nfo
        .premiered
        .as_deref()
        .or(nfo.release_date.as_deref())
        .or(nfo.aired.as_deref())
    {
        object.insert("premiereDate".to_owned(), json!(premiered));
    }
    if let Some(status) = nfo.status.as_deref() {
        object.insert("status".to_owned(), json!(status));
    }
    if let Some(language) = nfo.original_language.as_deref() {
        object.insert("originalLanguage".to_owned(), json!(language));
    }
    if let Some(last_air_date) = nfo.last_air_date.as_deref() {
        object.insert("lastAirDate".to_owned(), json!(last_air_date));
    }
    if let Some(runtime) = nfo.runtime {
        if let Some(runtime_ticks) = i64::from(runtime)
            .checked_mul(60)
            .and_then(|value| value.checked_mul(10_000_000))
        {
            object.insert("runtimeTicks".to_owned(), json!(runtime_ticks));
        }
    }
    if !nfo.provider_ids.is_empty() {
        let mut provider_ids = object
            .get("providerIds")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (provider, id) in
            crate::application::metadata::normalize_provider_ids(&nfo.provider_ids)
        {
            provider_ids.retain(|existing, _| !existing.eq_ignore_ascii_case(&provider));
            provider_ids.insert(provider, json!(id));
        }
        object.insert("providerIds".to_owned(), Value::Object(provider_ids));
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_user_data_json(
    state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    serde_json::to_value(LuxUserDataView::new(state)).unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_source_json(source: &CatalogSource) -> Value {
    serde_json::to_value(LuxCatalogSourceView::new(source)).unwrap_or(Value::Null)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) fn lux_catalog_chapter_json(
    chapter: &crate::application::catalog::CatalogChapter,
) -> Value {
    serde_json::to_value(LuxCatalogChapterView::new(chapter)).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};

    use serde_json::{Value, json};

    use super::{
        LuxCatalogCardView, LuxCatalogItemView, LuxCatalogPageView, LuxCatalogProjectionState,
        LuxGlobalCollectionCardView, LuxGlobalCollectionSourceCopyView, LuxItemDetailView,
        add_global_collection_card_fields, apply_local_nfo_details, lux_catalog_card_json,
        lux_catalog_card_json_with_user_state, lux_catalog_chapter_json, lux_catalog_item_json,
        lux_catalog_item_json_with_user_state, lux_catalog_items_json_for_user,
        lux_catalog_source_json, lux_global_collection_source_copy_json, lux_user_data_json,
    };
    use crate::{
        application::{
            access::MediaAccessService,
            catalog::{
                CatalogChapter, CatalogItem, CatalogItemProjection, CatalogPage, CatalogService,
                CatalogSource, CatalogStream, GlobalCollectionSourceCopy,
                GlobalCollectionSourceVersion,
            },
            libraries::LibraryService,
            nfo::LocalNfoDetails,
        },
        auth::users::UserStore,
        library::LibraryKind,
        storage::{StoredUserItemState, test_database},
    };

    fn rich_catalog_item(id: &str) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            library_id: "lib-1".to_owned(),
            item_type: "MOVIE".to_owned(),
            parent_id: Some("parent-1".to_owned()),
            series_id: Some("series-1".to_owned()),
            series_name: Some("Series One".to_owned()),
            season_number: Some(2),
            episode_number: Some(5),
            title: "Sample Title".to_owned(),
            sort_title: "sample title".to_owned(),
            original_title: Some("Original Sample".to_owned()),
            overview: Some("Overview text".to_owned()),
            premiere_date: Some("2024-01-15".to_owned()),
            last_air_date: Some("2024-06-01".to_owned()),
            status: Some("Ended".to_owned()),
            original_language: Some("en".to_owned()),
            provider_ids: BTreeMap::from([
                ("Tmdb".to_owned(), "123".to_owned()),
                ("imdb".to_owned(), "tt0000123".to_owned()),
            ]),
            season_count: Some(3),
            episode_count: Some(24),
            production_year: Some(2024),
            rating: Some(8.2),
            rating_source: Some("TMDB".to_owned()),
            runtime_ticks: Some(54_000_000_000),
            added_at: 1_700_000_123,
            updated_at: 1_700_000_456,
            poster_image_tag: Some("poster-tag".to_owned()),
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: Some("fanart-tag".to_owned()),
            fanart_image_tags: Vec::new(),
            thumb_image_tag: None,
            logo_image_tag: Some("logo-tag".to_owned()),
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources: vec![
                CatalogSource {
                    id: "src-alt".to_owned(),
                    source_kind: "LOCAL_FILE".to_owned(),
                    file_name: Some("movie.720p.mkv".to_owned()),
                    container: Some("mkv".to_owned()),
                    size: Some(1_000),
                    external_url: None,
                    edition_name: Some("Director's Cut".to_owned()),
                    quality_label: Some("720p".to_owned()),
                    bitrate: Some(500_000),
                    duration_ticks: Some(11_111),
                    is_default: false,
                    probe_status: "READY".to_owned(),
                    streams: Vec::new(),
                    chapters: Vec::new(),
                },
                CatalogSource {
                    id: "src-default".to_owned(),
                    source_kind: "LOCAL_FILE".to_owned(),
                    file_name: Some("movie.1080p.cd1.mkv".to_owned()),
                    container: Some("mkv".to_owned()),
                    size: Some(2_000),
                    external_url: None,
                    edition_name: None,
                    quality_label: Some("1080p".to_owned()),
                    bitrate: Some(2_000_000),
                    duration_ticks: Some(22_222),
                    is_default: true,
                    probe_status: "READY".to_owned(),
                    streams: vec![CatalogStream {
                        index: 0,
                        stream_type: "VIDEO".to_owned(),
                        codec: Some("hevc".to_owned()),
                        language: Some("und".to_owned()),
                        title: Some("Main Video".to_owned()),
                        is_external: false,
                        is_default: true,
                        is_forced: false,
                        details: BTreeMap::from([("Width".to_owned(), json!(1920))]),
                    }],
                    chapters: vec![
                        CatalogChapter {
                            start_position_ticks: -5,
                            name: Some("Invalid Negative".to_owned()),
                            marker_type: "CHAPTER".to_owned(),
                            chapter_index: 0,
                        },
                        CatalogChapter {
                            start_position_ticks: 100,
                            name: Some("Intro End".to_owned()),
                            marker_type: "INTRO_END".to_owned(),
                            chapter_index: 2,
                        },
                        CatalogChapter {
                            start_position_ticks: 100,
                            name: Some("Intro Start".to_owned()),
                            marker_type: "INTRO_START".to_owned(),
                            chapter_index: 1,
                        },
                    ],
                },
            ],
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    fn minimal_catalog_item(id: &str) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            library_id: "lib-1".to_owned(),
            item_type: "MOVIE".to_owned(),
            parent_id: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            title: "Minimal".to_owned(),
            sort_title: "minimal".to_owned(),
            original_title: None,
            overview: None,
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            provider_ids: BTreeMap::new(),
            season_count: None,
            episode_count: None,
            production_year: None,
            rating: None,
            rating_source: None,
            runtime_ticks: None,
            added_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            poster_image_tag: None,
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: None,
            fanart_image_tags: Vec::new(),
            thumb_image_tag: None,
            logo_image_tag: None,
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources: Vec::new(),
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    #[test]
    fn full_and_card_views_match_wire_json_contract() {
        let rich = rich_catalog_item("item-rich");
        let minimal = minimal_catalog_item("item-min");
        let user_state = StoredUserItemState {
            position_ticks: 12_345,
            is_played: true,
            is_favorite: true,
            hide_from_resume: false,
            play_count: 3,
            last_played_at: Some(1_700_111_222),
            version: 1,
        };
        let empty_state = StoredUserItemState {
            position_ticks: 0,
            is_played: false,
            is_favorite: false,
            hide_from_resume: false,
            play_count: 0,
            last_played_at: None,
            version: 1,
        };

        // Base full item (no userData / no pending flags)
        let full_base = lux_catalog_item_json(&rich);
        assert!(full_base.get("userData").is_none());
        assert!(full_base.get("metadataPending").is_none());
        assert_eq!(full_base["id"], "item-rich");
        assert_eq!(full_base["parentIndexNumber"], 2);
        assert_eq!(full_base["indexNumber"], 5);
        assert_eq!(
            full_base["imageTags"],
            json!({
                "poster": "poster-tag",
                "fanart": "fanart-tag",
                "thumb": null,
                "logo": "logo-tag",
            })
        );
        // Chapters filtered (negative removed) and sorted (INTRO_START before INTRO_END at same tick)
        let chapters = full_base["mediaSources"][1]["chapters"]
            .as_array()
            .expect("chapters array");
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0]["markerType"], "INTRO_START");
        assert_eq!(chapters[1]["markerType"], "INTRO_END");
        assert_eq!(
            lux_catalog_chapter_json(&rich.media_sources[1].chapters[2]),
            chapters[0]
        );
        assert_eq!(
            lux_catalog_source_json(&rich.media_sources[1]),
            full_base["mediaSources"][1]
        );

        // Full userData
        assert_eq!(
            lux_user_data_json(None),
            json!({
                "positionTicks": 0,
                "playCount": 0,
                "isFavorite": false,
                "isPlayed": false,
                "lastPlayedAt": null,
            })
        );
        let full_with_user = lux_catalog_item_json_with_user_state(&rich, Some(&user_state));
        assert_eq!(
            full_with_user["userData"],
            lux_user_data_json(Some(&user_state))
        );
        // Verify direct JSON serialization matches serde_json::Value roundtrip byte-for-byte
        let direct_bytes = serde_json::to_string(&LuxCatalogItemView::new_with_user_state(
            &rich,
            Some(&user_state),
        ))
        .expect("serialize item view");
        let value_bytes = serde_json::to_string(&full_with_user).expect("serialize item value");
        assert_eq!(direct_bytes, value_bytes);

        // Card item omits absent optional fields & empty imageTags, picks default source duration
        let min_card = lux_catalog_card_json(&minimal);
        assert_eq!(
            min_card,
            json!({
                "id": "item-min",
                "libraryId": "lib-1",
                "itemType": "MOVIE",
                "title": "Minimal",
                "addedAt": 1_700_000_000,
            })
        );
        let min_card_user = lux_catalog_card_json_with_user_state(&minimal, Some(&empty_state));
        assert_eq!(min_card_user["userData"], json!({}));

        let rich_card = lux_catalog_card_json_with_user_state(&rich, Some(&user_state));
        assert_eq!(rich_card["defaultDurationTicks"], 22_222);
        assert_eq!(
            rich_card["imageTags"],
            json!({
                "poster": "poster-tag",
                "fanart": "fanart-tag",
                "logo": "logo-tag",
            })
        );
        assert!(rich_card["imageTags"].get("thumb").is_none());
        assert_eq!(
            rich_card["userData"],
            json!({
                "positionTicks": 12_345,
                "playCount": 3,
                "isFavorite": true,
                "isPlayed": true,
                "lastPlayedAt": 1_700_111_222,
            })
        );
        let card_direct_bytes = serde_json::to_string(&LuxCatalogCardView::new_with_user_state(
            &rich,
            Some(&user_state),
        ))
        .expect("serialize card view");
        let card_value_bytes = serde_json::to_string(&rich_card).expect("serialize card value");
        assert_eq!(card_direct_bytes, card_value_bytes);
    }

    #[test]
    fn item_detail_view_matches_value_mutation_and_nfo_overrides() {
        let rich = rich_catalog_item("item-detail");
        let user_state = StoredUserItemState {
            position_ticks: 99,
            is_played: false,
            is_favorite: true,
            hide_from_resume: false,
            play_count: 1,
            last_played_at: None,
            version: 1,
        };
        let nfo = LocalNfoDetails {
            rating: Some(9.1),
            release_date: Some("2023-11-20".to_owned()),
            runtime: Some(125),
            status: Some("Continuing".to_owned()),
            original_language: Some("ja".to_owned()),
            last_air_date: Some("2025-02-01".to_owned()),
            provider_ids: BTreeMap::from([
                ("TMDB".to_owned(), "999".to_owned()),
                ("tvdb".to_owned(), "555".to_owned()),
            ]),
            ..LocalNfoDetails::default()
        };

        let mut expected = lux_catalog_item_json_with_user_state(&rich, Some(&user_state));
        if let Value::Object(object) = &mut expected {
            object.insert("addedAt".to_owned(), json!(rich.added_at));
            object.insert("actors".to_owned(), json!([]));
            object.insert("nfo".to_owned(), json!(Some(&nfo)));
            object.insert("metadataPending".to_owned(), json!(true));
            object.insert("localMetadataPending".to_owned(), json!(false));
            apply_local_nfo_details(object, &nfo);
        }

        // Without path (load_lux_item_detail)
        let view_without_path =
            LuxItemDetailView::new(&rich, Some(&user_state), true, false, &[], Some(&nfo));
        let actual_without_path: Value =
            serde_json::from_str(&serde_json::to_string(&view_without_path).expect("serialize"))
                .expect("parse");
        assert_eq!(actual_without_path, expected);
        assert!(actual_without_path.get("path").is_none());

        // With path = None -> "path": null
        let view_null_path =
            LuxItemDetailView::new(&rich, Some(&user_state), true, false, &[], Some(&nfo))
                .with_path(None);
        let actual_null_path: Value =
            serde_json::from_str(&serde_json::to_string(&view_null_path).expect("serialize"))
                .expect("parse");
        expected["path"] = Value::Null;
        assert_eq!(actual_null_path, expected);

        // With path = Some("/media/movie.mkv")
        let view_with_path =
            LuxItemDetailView::new(&rich, Some(&user_state), true, false, &[], Some(&nfo))
                .with_path(Some("/media/movie.mkv"));
        let actual_with_path: Value =
            serde_json::from_str(&serde_json::to_string(&view_with_path).expect("serialize"))
                .expect("parse");
        expected["path"] = json!("/media/movie.mkv");
        assert_eq!(actual_with_path, expected);
    }

    #[test]
    fn collection_and_page_views_match_value_helpers() {
        let rich = rich_catalog_item("item-col");
        let projection_state = LuxCatalogProjectionState {
            user_states: HashMap::new(),
            pending_item_ids: HashSet::from(["item-col".to_owned()]),
            local_metadata_pending_item_ids: HashSet::new(),
        };

        // Global collection card (Full & Card)
        let mut expected_card = lux_catalog_item_json_with_user_state(&rich, None);
        add_global_collection_card_fields(&mut expected_card, 7, Some("poster-item-1"));
        let actual_card: Value = serde_json::from_str(
            &serde_json::to_string(&LuxGlobalCollectionCardView::new(
                LuxCatalogItemView::new_with_user_state(&rich, None),
                7,
                Some("poster-item-1"),
            ))
            .expect("serialize collection card"),
        )
        .expect("parse collection card");
        assert_eq!(actual_card, expected_card);

        // Global collection source copy
        let source_copy = GlobalCollectionSourceCopy {
            item_id: "src-item-1".to_owned(),
            library_id: "lib-1".to_owned(),
            library_name: "Movies".to_owned(),
            title: "Sample".to_owned(),
            poster_image_tag: Some("tag-1".to_owned()),
            versions: vec![GlobalCollectionSourceVersion {
                id: "ver-1".to_owned(),
                edition_name: Some("IMAX".to_owned()),
                quality_label: Some("4K".to_owned()),
                container: Some("mkv".to_owned()),
            }],
        };
        let actual_source_copy: Value = serde_json::from_str(
            &serde_json::to_string(&LuxGlobalCollectionSourceCopyView::new(&source_copy))
                .expect("serialize source copy"),
        )
        .expect("parse source copy");
        assert_eq!(
            actual_source_copy,
            lux_global_collection_source_copy_json(&source_copy)
        );

        // Page view with and without total
        let page_with_total = CatalogPage::new(vec![rich.clone()], 15, 0, 10);
        let actual_page: Value = serde_json::from_str(
            &serde_json::to_string(&LuxCatalogPageView::new(
                &page_with_total,
                &projection_state,
                CatalogItemProjection::Full,
            ))
            .expect("serialize page"),
        )
        .expect("parse page");
        assert_eq!(actual_page["total"], 15);
        assert_eq!(actual_page["hasNext"], true);
        assert_eq!(actual_page["page"], 1);
        assert_eq!(actual_page["pageSize"], 10);
        assert_eq!(actual_page["items"][0]["metadataPending"], true);
        assert_eq!(actual_page["items"][0]["localMetadataPending"], false);

        let page_without_total = CatalogPage::without_total(vec![rich], 10, 10, false);
        let actual_no_total: Value = serde_json::from_str(
            &serde_json::to_string(&LuxCatalogPageView::new(
                &page_without_total,
                &projection_state,
                CatalogItemProjection::Card,
            ))
            .expect("serialize card page"),
        )
        .expect("parse card page");
        assert!(actual_no_total.get("total").is_none());
        assert_eq!(actual_no_total["hasNext"], false);
        assert_eq!(actual_no_total["page"], 2);
        assert_eq!(actual_no_total["pageSize"], 10);
        assert_eq!(actual_no_total["items"][0]["metadataPending"], true);
    }

    #[tokio::test]
    async fn lux_catalog_items_json_for_user_matches_borrowed_page_view()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let users = UserStore::new(database.clone())?;
        let user = users
            .create_user("dto-test", "DTO Test", "password-for-tests", true)
            .await?;
        let user_id = user.id.to_string();
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let item_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Parity Movie', 'Parity Movie', 'LOCAL_CONFIRMED')",
        )
        .bind(&item_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        let catalog =
            CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
        let mut item = minimal_catalog_item(&item_id);
        item.library_id = library_id;
        let items = vec![item];
        let values = lux_catalog_items_json_for_user(&catalog, &user_id, &items).await?;
        let page = CatalogPage::new(items, 1, 0, 50);
        let projection_state =
            super::load_lux_catalog_projection_state(&catalog, &user_id, &page.items).await?;
        let page_value: Value = serde_json::from_str(&serde_json::to_string(
            &LuxCatalogPageView::new(&page, &projection_state, CatalogItemProjection::Full),
        )?)?;
        assert_eq!(page_value["items"], Value::Array(values));
        Ok(())
    }
}
