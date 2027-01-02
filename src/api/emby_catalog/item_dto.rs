use std::borrow::Cow;

use serde::ser::{SerializeMap, SerializeSeq};

use super::*;

const EMPTY_STR_SLICE: &[&str] = &[];

struct EmptyObject;

impl Serialize for EmptyObject {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_map(Some(0))?.end()
    }
}

pub(in super::super) struct EmbyItemImageTags<'a> {
    pub(super) poster: Option<&'a str>,
    pub(super) fanart: Option<&'a str>,
    pub(super) fanart_tags: Vec<&'a str>,
    pub(super) thumb: Option<&'a str>,
    pub(super) logo: Option<&'a str>,
    pub(super) banner: Option<&'a str>,
    pub(super) disc: Option<&'a str>,
    pub(super) art: Option<&'a str>,
    pub(super) wallpaper: Option<&'a str>,
    pub(super) series_primary: Option<&'a str>,
    pub(super) series_fanart_tags: Vec<&'a str>,
    pub(super) series_logo: Option<&'a str>,
    pub(super) series_thumb: Option<&'a str>,
}

impl<'a> EmbyItemImageTags<'a> {
    pub(super) fn from_item(item: &'a CatalogItem) -> Self {
        Self {
            poster: item.poster_image_tag.as_deref(),
            fanart: item.fanart_image_tag.as_deref(),
            fanart_tags: item.fanart_image_tags.iter().map(String::as_str).collect(),
            thumb: item.thumb_image_tag.as_deref(),
            logo: item.logo_image_tag.as_deref(),
            banner: item.banner_image_tag.as_deref(),
            disc: item.disc_image_tag.as_deref(),
            art: item.art_image_tag.as_deref(),
            wallpaper: item.wallpaper_image_tag.as_deref(),
            series_primary: item.series_primary_image_tag.as_deref(),
            series_fanart_tags: item
                .series_fanart_image_tags
                .iter()
                .map(String::as_str)
                .collect(),
            series_logo: item.series_logo_image_tag.as_deref(),
            series_thumb: item.series_thumb_image_tag.as_deref(),
        }
    }

    /// Projects stored image-tag rows onto a borrowed `CatalogItem` with the exact semantics of
    /// [`CatalogService::populate_image_tags`], avoiding full-page item clones on cached pages.
    pub(in super::super) fn from_item_and_stored(
        item: &'a CatalogItem,
        stored: &'a HashMap<String, Vec<crate::storage::StoredCatalogImageTag>>,
    ) -> Self {
        let mut poster = item.poster_image_tag.as_deref();
        let mut fanart = item.fanart_image_tag.as_deref();
        let mut fanart_tags = Vec::new();
        let mut thumb = item.thumb_image_tag.as_deref();
        let mut logo = item.logo_image_tag.as_deref();
        let mut banner = item.banner_image_tag.as_deref();
        let mut disc = item.disc_image_tag.as_deref();
        let mut art = item.art_image_tag.as_deref();
        let mut wallpaper = item.wallpaper_image_tag.as_deref();
        if let Some(item_tags) = stored.get(&item.id) {
            for tag in item_tags {
                if tag.image_type != "FANART" && tag.image_index != 0 {
                    continue;
                }
                match tag.image_type.as_str() {
                    "POSTER" => poster = Some(tag.id.as_str()),
                    "FANART" => fanart_tags.push(tag.id.as_str()),
                    "THUMB" => thumb = Some(tag.id.as_str()),
                    "LOGO" => logo = Some(tag.id.as_str()),
                    "BANNER" => banner = Some(tag.id.as_str()),
                    "DISC" => disc = Some(tag.id.as_str()),
                    "ART" => art = Some(tag.id.as_str()),
                    "WALLPAPER" => wallpaper = Some(tag.id.as_str()),
                    _ => {}
                }
            }
            fanart = fanart_tags.first().copied();
        }

        let mut series_primary = item.series_primary_image_tag.as_deref();
        let mut series_fanart_tags: Vec<&'a str> = item
            .series_fanart_image_tags
            .iter()
            .map(String::as_str)
            .collect();
        let mut series_logo = item.series_logo_image_tag.as_deref();
        let mut series_thumb = item.series_thumb_image_tag.as_deref();
        if matches!(item.item_type.as_str(), "SEASON" | "EPISODE")
            && let Some(series_id) = item.series_id.as_deref().or(item.parent_id.as_deref())
            && let Some(series_tags) = stored.get(series_id)
        {
            let mut series_fanart = Vec::new();
            for tag in series_tags {
                match tag.image_type.as_str() {
                    "POSTER" if tag.image_index == 0 => {
                        series_primary = Some(tag.id.as_str());
                    }
                    "FANART" if tag.image_index == 0 => {
                        series_fanart.push(tag.id.as_str());
                    }
                    "LOGO" if tag.image_index == 0 => {
                        series_logo = Some(tag.id.as_str());
                    }
                    "THUMB" if tag.image_index == 0 => {
                        series_thumb = Some(tag.id.as_str());
                    }
                    _ => {}
                }
            }
            series_fanart_tags = series_fanart;
        }

        Self {
            poster,
            fanart,
            fanart_tags,
            thumb,
            logo,
            banner,
            disc,
            art,
            wallpaper,
            series_primary,
            series_fanart_tags,
            series_logo,
            series_thumb,
        }
    }
}

pub(in super::super) struct EmbyItemJsonOptions<'a> {
    pub(super) nfo: Option<&'a LocalNfoDetails>,
    pub(super) can_download: bool,
    pub(super) can_delete: bool,
    pub(super) field_set: EmbyFieldSet,
    pub(super) primary_image_aspect_ratio: Option<f64>,
    pub(super) include_top_level_media_streams: bool,
    pub(super) unplayed_item_count: Option<i64>,
    pub(super) image_tags: Option<EmbyItemImageTags<'a>>,
    pub(super) chapters_by_source:
        Option<&'a HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
}

pub(super) struct EmbyCatalogItemView<'a> {
    item: &'a CatalogItem,
    server_id: &'a str,
    user_state: Option<&'a crate::storage::StoredUserItemState>,
    options: EmbyItemJsonOptions<'a>,
    include_user_data: bool,
    image_type_limit: Option<i64>,
    enabled_image_types: Option<&'a [String]>,
    strm_path: Option<&'a str>,
    preferred_source_id: Option<&'a str>,
    people: Option<&'a [crate::application::people::ActorView]>,
    child_count_override: Option<i64>,
    recursive_item_count_override: Option<i64>,
    is_folder_override: Option<bool>,
}

impl<'a> EmbyCatalogItemView<'a> {
    pub(super) fn new(
        item: &'a CatalogItem,
        server_id: &'a str,
        user_state: Option<&'a crate::storage::StoredUserItemState>,
        options: EmbyItemJsonOptions<'a>,
    ) -> Self {
        Self {
            item,
            server_id,
            user_state,
            options,
            include_user_data: true,
            image_type_limit: None,
            enabled_image_types: None,
            strm_path: None,
            preferred_source_id: None,
            people: None,
            child_count_override: None,
            recursive_item_count_override: None,
            is_folder_override: None,
        }
    }

    pub(super) fn with_include_user_data(mut self, include_user_data: bool) -> Self {
        self.include_user_data = include_user_data;
        self
    }

    pub(super) fn with_image_type_limit(mut self, image_type_limit: Option<i64>) -> Self {
        self.image_type_limit = image_type_limit;
        self
    }

    pub(super) fn with_enabled_image_types(
        mut self,
        enabled_image_types: Option<&'a [String]>,
    ) -> Self {
        self.enabled_image_types = enabled_image_types;
        self
    }

    pub(super) fn with_strm_path(mut self, strm_path: Option<&'a str>) -> Self {
        self.strm_path = strm_path;
        self
    }

    pub(super) fn with_preferred_source_id(mut self, preferred_source_id: Option<&'a str>) -> Self {
        self.preferred_source_id = preferred_source_id;
        self
    }

    pub(super) fn with_people(
        mut self,
        people: Option<&'a [crate::application::people::ActorView]>,
    ) -> Self {
        self.people = people;
        self
    }

    pub(super) fn with_count_overrides(
        mut self,
        child_count: Option<i64>,
        recursive_item_count: Option<i64>,
    ) -> Self {
        self.child_count_override = child_count;
        self.recursive_item_count_override = recursive_item_count;
        self
    }

    pub(super) fn with_is_folder_override(mut self, is_folder: Option<bool>) -> Self {
        self.is_folder_override = is_folder;
        self
    }
}

struct EmbyImageTagsView<'a, 'b> {
    item_type: &'a str,
    tags: &'b EmbyItemImageTags<'a>,
    allowed: Option<&'a [String]>,
}

impl EmbyImageTagsView<'_, '_> {
    fn allows(&self, key_lower: &str) -> bool {
        self.allowed
            .is_none_or(|allowed| allowed.iter().any(|candidate| candidate == key_lower))
    }
}

impl Serialize for EmbyImageTagsView<'_, '_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if self.allows("primary") {
            if let Some(tag) = self.tags.poster {
                map.serialize_entry("Primary", tag)?;
            } else if self.item_type == "EPISODE"
                && let Some(tag) = self.tags.thumb
            {
                // Filmly requests episode thumbnails through the standard Primary
                // image tag. A local Kodi-style `-thumb` image is the episode's
                // primary artwork when no dedicated poster exists.
                map.serialize_entry("Primary", tag)?;
            }
        }
        if self.allows("logo")
            && let Some(tag) = self.tags.logo
        {
            map.serialize_entry("Logo", tag)?;
        }
        if self.allows("thumb")
            && let Some(tag) = self.tags.thumb
        {
            map.serialize_entry("Thumb", tag)?;
        }
        if self.allows("banner")
            && let Some(tag) = self.tags.banner
        {
            map.serialize_entry("Banner", tag)?;
        }
        if self.allows("disc")
            && let Some(tag) = self.tags.disc
        {
            map.serialize_entry("Disc", tag)?;
        }
        if self.allows("art")
            && let Some(tag) = self.tags.art
        {
            map.serialize_entry("Art", tag)?;
        }
        if self.allows("wallpaper")
            && let Some(tag) = self.tags.wallpaper
        {
            map.serialize_entry("Wallpaper", tag)?;
        }
        if self.allows("backdrop")
            && let Some(tag) = self.tags.fanart_tags.first().copied().or(self.tags.fanart)
        {
            // Emby exposes the first backdrop through `ImageTags` as well as the
            // full list in `BackdropImageTags`. Filmly derives its backdrop tag
            // from `ImageTags["Backdrop"]`, so an item without this key renders no
            // background even though `BackdropImageTags` is populated.
            map.serialize_entry("Backdrop", tag)?;
        }
        map.end()
    }
}

struct EmbyBackdropTagsView<'a> {
    fanart: Option<&'a str>,
    fanart_tags: &'a [&'a str],
    allowed: Option<&'a [String]>,
    limit: Option<usize>,
}

impl Serialize for EmbyBackdropTagsView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self
            .allowed
            .is_some_and(|allowed| !allowed.iter().any(|candidate| candidate == "backdrop"))
        {
            return serializer.serialize_seq(Some(0))?.end();
        }
        if self.fanart_tags.is_empty() {
            match self.fanart {
                Some(tag) if self.limit.is_none_or(|limit| limit > 0) => {
                    let mut seq = serializer.serialize_seq(Some(1))?;
                    seq.serialize_element(tag)?;
                    seq.end()
                }
                _ => serializer.serialize_seq(Some(0))?.end(),
            }
        } else {
            let slice = match self.limit {
                Some(limit) if self.fanart_tags.len() > limit => &self.fanart_tags[..limit],
                _ => self.fanart_tags,
            };
            slice.serialize(serializer)
        }
    }
}

struct EmbyUserDataView<'a> {
    user_state: Option<&'a crate::storage::StoredUserItemState>,
    played_percentage: Option<f64>,
    unplayed_item_count: Option<i64>,
    is_series_or_season: bool,
}

impl Serialize for EmbyUserDataView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry(
            "PlaybackPositionTicks",
            &self
                .user_state
                .map(|state| state.position_ticks)
                .unwrap_or_default(),
        )?;
        map.serialize_entry(
            "PlayCount",
            &self
                .user_state
                .map(|state| state.play_count)
                .unwrap_or_default(),
        )?;
        map.serialize_entry(
            "IsFavorite",
            &self
                .user_state
                .map(|state| state.is_favorite)
                .unwrap_or(false),
        )?;
        map.serialize_entry(
            "Played",
            &self
                .user_state
                .map(|state| state.is_played)
                .unwrap_or(false),
        )?;
        map.serialize_entry(
            "HideFromResume",
            &self
                .user_state
                .map(|state| state.hide_from_resume)
                .unwrap_or(false),
        )?;
        if let Some(played_percentage) = self.played_percentage {
            map.serialize_entry("PlayedPercentage", &played_percentage)?;
        }
        if let Some(last_played_at) = self.user_state.and_then(|state| state.last_played_at)
            && let Some(last_played_date) = emby_timestamp(last_played_at)
        {
            map.serialize_entry("LastPlayedDate", &last_played_date)?;
        }
        if let Some(unplayed_item_count) = self.unplayed_item_count
            && self.is_series_or_season
        {
            map.serialize_entry("UnplayedItemCount", &unplayed_item_count)?;
        }
        map.end()
    }
}

struct EmbyNamedItemsSeq<'a> {
    kind: &'static str,
    names: &'a [String],
}

struct EmbyNamedItemView<'a> {
    kind: &'static str,
    name: &'a str,
}

impl Serialize for EmbyNamedItemView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("Name", self.name)?;
        map.serialize_entry("Id", &emby_stable_named_id(self.kind, self.name))?;
        map.end()
    }
}

impl Serialize for EmbyNamedItemsSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.names.len()))?;
        for name in self.names {
            seq.serialize_element(&EmbyNamedItemView {
                kind: self.kind,
                name: name.as_str(),
            })?;
        }
        seq.end()
    }
}

struct EmbyRemoteTrailersSeq<'a>(&'a [String]);

struct EmbyRemoteTrailerView<'a> {
    index: usize,
    url: &'a str,
}

impl Serialize for EmbyRemoteTrailerView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("Url", self.url)?;
        map.serialize_entry("Name", &format!("Trailer {}", self.index + 1))?;
        map.end()
    }
}

impl Serialize for EmbyRemoteTrailersSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for (index, url) in self.0.iter().enumerate() {
            seq.serialize_element(&EmbyRemoteTrailerView {
                index,
                url: url.as_str(),
            })?;
        }
        seq.end()
    }
}

struct EmbyWebsiteExternalUrlSeq<'a>(&'a str);

struct EmbyWebsiteExternalUrlView<'a>(&'a str);

impl Serialize for EmbyWebsiteExternalUrlView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("Name", "Website")?;
        map.serialize_entry("Url", self.0)?;
        map.end()
    }
}

impl Serialize for EmbyWebsiteExternalUrlSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(1))?;
        seq.serialize_element(&EmbyWebsiteExternalUrlView(self.0))?;
        seq.end()
    }
}

struct EmbyItemMediaSourcesSeq<'a> {
    item: &'a CatalogItem,
    public_item_id: &'a str,
    include_media_streams: bool,
    include_chapters: bool,
    chapters_by_source: Option<&'a HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
    preferred_source_id: Option<&'a str>,
}

impl<'a> EmbyItemMediaSourcesSeq<'a> {
    fn source_view(&self, source: &'a CatalogSource) -> EmbyMediaSourceView<'a> {
        EmbyMediaSourceView {
            item_id: &self.item.id,
            public_item_id: Some(self.public_item_id),
            source,
            media_source_path: emby_safe_media_source_path_cow(self.item, source),
            runtime_ticks: emby_source_runtime_ticks(self.item, source),
            include_media_streams: self.include_media_streams,
            strm_resolver_available: false,
            include_chapters: self.include_chapters,
            chapters_by_source: self.chapters_by_source,
        }
    }
}

impl Serialize for EmbyItemMediaSourcesSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let preferred_index = self.preferred_source_id.and_then(|preferred| {
            let preferred_internal = emby_internal_source_id(preferred);
            self.item.media_sources.iter().position(|source| {
                source.id == preferred
                    || source.id == preferred_internal
                    || emby_public_source_id(&source.id, &source.source_kind) == preferred
            })
        });
        let mut seq = serializer.serialize_seq(Some(self.item.media_sources.len()))?;
        if let Some(preferred_index) = preferred_index
            && let Some(source) = self.item.media_sources.get(preferred_index)
        {
            seq.serialize_element(&self.source_view(source))?;
        }
        for (index, source) in self.item.media_sources.iter().enumerate() {
            if Some(index) == preferred_index {
                continue;
            }
            seq.serialize_element(&self.source_view(source))?;
        }
        seq.end()
    }
}

struct EmbyItemPeopleSeq<'a> {
    actors: &'a [crate::application::people::ActorView],
    nfo: Option<&'a LocalNfoDetails>,
    server_id: &'a str,
}

impl Serialize for EmbyItemPeopleSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let crew_len = self
            .nfo
            .map_or(0, |nfo| nfo.directors.len() + nfo.writers.len());
        let mut seq = serializer.serialize_seq(Some(self.actors.len() + crew_len))?;
        for actor in self.actors {
            seq.serialize_element(&EmbyPersonView::credit(actor, self.server_id))?;
        }
        if let Some(nfo) = self.nfo {
            for (person_type, credits) in [("Director", &nfo.directors), ("Writer", &nfo.writers)] {
                for credit in credits {
                    seq.serialize_element(&EmbyNfoCrewCreditView::new(person_type, credit))?;
                }
            }
        }
        seq.end()
    }
}

impl Serialize for EmbyCatalogItemView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let item = self.item;
        let field_set = self.options.field_set;
        let nfo = self.options.nfo;
        let computed_tags;
        let tags: &EmbyItemImageTags<'_> = match self.options.image_tags.as_ref() {
            Some(tags) => tags,
            None => {
                computed_tags = EmbyItemImageTags::from_item(item);
                &computed_tags
            }
        };
        let public_item_id = emby_public_id(&item.id);
        let default_source = item
            .media_sources
            .iter()
            .find(|source| source.is_default)
            .or_else(|| item.media_sources.first());
        let base_runtime_ticks = emby_item_runtime_ticks(item);
        let played_percentage = self.user_state.and_then(|state| {
            if state.position_ticks <= 0 {
                return None;
            }
            let runtime_ticks = base_runtime_ticks.filter(|value| *value > 0)?;
            Some(
                (state.position_ticks.max(0) as f64 * 100.0 / runtime_ticks as f64)
                    .clamp(0.0, 100.0),
            )
        });
        let parent_id = emby_public_id(item.parent_id.as_deref().unwrap_or(&item.library_id));
        let child_count = match item.item_type.as_str() {
            "SERIES" => item.season_count,
            "SEASON" => item.episode_count,
            _ => None,
        };
        let recursive_item_count = match item.item_type.as_str() {
            "SERIES" | "SEASON" => item.episode_count,
            _ => None,
        };
        let index_number = if item.item_type == "SEASON" {
            item.season_number
        } else {
            item.episode_number
        };
        let season_id = if item.item_type == "EPISODE" {
            item.parent_id.as_deref().map(emby_public_id)
        } else {
            None
        };
        // Emby always exposes the series relationship on season and episode DTOs.
        // Filmly uses the season's SeriesId to construct the subsequent Episodes URL.
        let series_id = item
            .series_id
            .as_deref()
            .or_else(|| (item.item_type == "SEASON").then_some(item.parent_id.as_deref())?)
            .map(emby_public_id);
        let season_name: Option<Cow<'_, str>> = if item.item_type == "SEASON" {
            Some(Cow::Borrowed(item.title.as_str()))
        } else if item.item_type == "EPISODE" {
            item.season_number
                .map(|number| Cow::Owned(format!("Season {number:02}")))
        } else {
            None
        };
        let is_folder = matches!(
            item.item_type.as_str(),
            "SERIES" | "SEASON" | "BOX_SET" | "FOLDER"
        );
        // Emby advertises sync capability on item details for playable media and
        // series containers. The list projection intentionally keeps the legacy
        // compact capability shape used by existing clients.
        let basic_sync_requested = field_set.explicitly_includes(EmbyField::BasicSyncInfo);
        let supports_sync = (!is_folder || item.item_type == "SERIES")
            && (self.options.include_top_level_media_streams
                || (basic_sync_requested && item.item_type == "EPISODE"));
        let is_season_or_episode = matches!(item.item_type.as_str(), "SEASON" | "EPISODE");

        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("Name", &item.title)?;
        map.serialize_entry("Id", &public_item_id)?;
        map.serialize_entry("ServerId", self.server_id)?;
        map.serialize_entry("Type", emby_item_type(&item.item_type))?;
        map.serialize_entry("IsFolder", &self.is_folder_override.unwrap_or(is_folder))?;
        map.serialize_entry("ParentId", &parent_id)?;
        if self.image_type_limit == Some(0) {
            map.serialize_entry("ImageTags", &EmptyObject)?;
            map.serialize_entry("BackdropImageTags", EMPTY_STR_SLICE)?;
        } else {
            let backdrop_limit = self
                .image_type_limit
                .filter(|limit| *limit > 0)
                .map(|limit| limit as usize);
            map.serialize_entry(
                "ImageTags",
                &EmbyImageTagsView {
                    item_type: &item.item_type,
                    tags,
                    allowed: self.enabled_image_types,
                },
            )?;
            map.serialize_entry(
                "BackdropImageTags",
                &EmbyBackdropTagsView {
                    fanart: tags.fanart,
                    fanart_tags: tags.fanart_tags.as_slice(),
                    allowed: self.enabled_image_types,
                    limit: backdrop_limit,
                },
            )?;
        }
        if self.include_user_data {
            map.serialize_entry(
                "UserData",
                &EmbyUserDataView {
                    user_state: self.user_state,
                    played_percentage,
                    unplayed_item_count: self.options.unplayed_item_count,
                    is_series_or_season: matches!(item.item_type.as_str(), "SERIES" | "SEASON"),
                },
            )?;
        }
        // Emby reports a media type only for playable items; folders, series and box sets leave it
        // null so clients do not treat them as videos.
        if let Some(media_type) = emby_media_type(&item.item_type) {
            map.serialize_entry("MediaType", media_type)?;
        }

        if field_set.is_all() {
            map.serialize_entry("SortName", &item.sort_title)?;
            map.serialize_entry("ForcedSortName", &item.sort_title)?;
            map.serialize_entry(
                "OriginalTitle",
                item.original_title.as_deref().unwrap_or(""),
            )?;
            map.serialize_entry("LockData", &false)?;
            map.serialize_entry("LockedFields", EMPTY_STR_SLICE)?;
            map.serialize_entry("TagItems", EMPTY_STR_SLICE)?;
            map.serialize_entry("LocalTrailerCount", &0_i64)?;
            map.serialize_entry("Etag", &emby_item_etag(&item.id))?;
            map.serialize_entry("DisplayPreferencesId", &public_item_id)?;
            map.serialize_entry("PresentationUniqueKey", &public_item_id)?;
        }
        if field_set.includes(EmbyField::BasicSyncInfo) {
            map.serialize_entry("SupportsSync", &supports_sync)?;
        }
        if field_set.includes(EmbyField::CanDelete) {
            map.serialize_entry("CanDelete", &self.options.can_delete)?;
        }
        if field_set.includes(EmbyField::CanDownload) {
            map.serialize_entry("CanDownload", &(self.options.can_download && !is_folder))?;
        }
        if field_set.is_all() || is_season_or_episode {
            map.serialize_entry(
                "ParentBackdropImageTags",
                tags.series_fanart_tags.as_slice(),
            )?;
        }

        if let Some(website) = nfo
            .filter(|_| {
                field_set.includes(EmbyField::ExternalUrls)
                    || field_set.includes(EmbyField::HomePageUrl)
            })
            .and_then(|nfo| nfo.website.as_deref())
        {
            map.serialize_entry("ExternalUrls", &EmbyWebsiteExternalUrlSeq(website))?;
        } else if field_set.is_all() {
            map.serialize_entry("ExternalUrls", EMPTY_STR_SLICE)?;
        }
        if let Some(trailers) = nfo
            .filter(|_| field_set.includes(EmbyField::RemoteTrailers))
            .map(|nfo| nfo.trailers.as_slice())
            .filter(|trailers| !trailers.is_empty())
        {
            map.serialize_entry("RemoteTrailers", &EmbyRemoteTrailersSeq(trailers))?;
        } else if field_set.is_all() {
            map.serialize_entry("RemoteTrailers", EMPTY_STR_SLICE)?;
        }
        if let Some(tagline) = nfo
            .filter(|_| field_set.includes(EmbyField::Taglines))
            .and_then(|nfo| nfo.tagline.as_deref())
            .filter(|tagline| !tagline.is_empty())
        {
            map.serialize_entry("Taglines", std::slice::from_ref(&tagline))?;
        } else if field_set.is_all() {
            map.serialize_entry("Taglines", EMPTY_STR_SLICE)?;
        }
        if field_set.includes(EmbyField::Genres) {
            if let Some(genres) = nfo
                .map(|nfo| nfo.genres.as_slice())
                .filter(|genres| !genres.is_empty())
            {
                map.serialize_entry("Genres", genres)?;
            } else {
                map.serialize_entry("Genres", EMPTY_STR_SLICE)?;
            }
        }
        if let Some(genres) = nfo
            .filter(|_| field_set.includes(EmbyField::GenreItems))
            .map(|nfo| nfo.genres.as_slice())
            .filter(|genres| !genres.is_empty())
        {
            map.serialize_entry(
                "GenreItems",
                &EmbyNamedItemsSeq {
                    kind: "genre",
                    names: genres,
                },
            )?;
        } else if field_set.includes(EmbyField::Genres) || field_set.includes(EmbyField::GenreItems)
        {
            map.serialize_entry("GenreItems", EMPTY_STR_SLICE)?;
        }
        if let Some(studios) = nfo
            .filter(|_| field_set.includes(EmbyField::Studios))
            .map(|nfo| nfo.studios.as_slice())
            .filter(|studios| !studios.is_empty())
        {
            map.serialize_entry(
                "Studios",
                &EmbyNamedItemsSeq {
                    kind: "studio",
                    names: studios,
                },
            )?;
        } else if field_set.is_all() {
            map.serialize_entry("Studios", EMPTY_STR_SLICE)?;
        }
        if field_set.includes(EmbyField::ProviderIds) {
            match nfo.filter(|nfo| !nfo.provider_ids.is_empty()) {
                Some(nfo) if item.provider_ids.is_empty() => {
                    map.serialize_entry("ProviderIds", &emby_provider_ids(&nfo.provider_ids))?;
                }
                Some(nfo) => {
                    let mut provider_ids = item.provider_ids.clone();
                    provider_ids.extend(
                        nfo.provider_ids
                            .iter()
                            .map(|(key, value)| (key.clone(), value.clone())),
                    );
                    map.serialize_entry("ProviderIds", &emby_provider_ids(&provider_ids))?;
                }
                None if item.provider_ids.is_empty() => {
                    map.serialize_entry("ProviderIds", &EmptyObject)?;
                }
                None => {
                    map.serialize_entry("ProviderIds", &emby_provider_ids(&item.provider_ids))?;
                }
            }
        }

        // Emby always emits the item's creation/modification timestamps and a
        // filesystem path on detail DTOs. Lux ids are UUIDv7, so the embedded
        // timestamp is the real item creation time; the path is a stable
        // placeholder unless the authorized Emby STRM projection can supply
        // the indexed `.strm` file path.
        if field_set.is_all() {
            if let Some(created) = emby_timestamp(item.added_at) {
                map.serialize_entry("DateCreated", &created)?;
            }
            if let Some(saved) = emby_timestamp(item.updated_at) {
                map.serialize_entry("DateLastSaved", &saved)?;
                map.serialize_entry("DateModified", &saved)?;
            }
        } else {
            let want_date_modified = field_set.includes(EmbyField::DateModified);
            let want_date_created = field_set.includes(EmbyField::DateCreated);
            let want_date_last_saved = field_set.includes(EmbyField::DateLastSaved);
            let updated_timestamp = (want_date_modified || want_date_last_saved)
                .then(|| emby_timestamp(item.updated_at))
                .flatten();
            if want_date_modified && let Some(modified) = updated_timestamp.as_deref() {
                map.serialize_entry("DateModified", modified)?;
            }
            if (want_date_created || want_date_last_saved)
                && let Some(created) = emby_timestamp(item.added_at)
            {
                if want_date_created {
                    map.serialize_entry("DateCreated", &created)?;
                }
                if want_date_last_saved {
                    map.serialize_entry(
                        "DateLastSaved",
                        updated_timestamp.as_deref().unwrap_or(created.as_str()),
                    )?;
                }
            }
        }
        if field_set.includes(EmbyField::Path) {
            if let Some(strm_path) = self.strm_path {
                map.serialize_entry("Path", strm_path)?;
            } else {
                map.serialize_entry("Path", &emby_safe_path(item, default_source))?;
            }
        }

        let official_rating = nfo
            .filter(|_| field_set.includes(EmbyField::OfficialRating))
            .and_then(|nfo| nfo.certification.as_deref())
            .or_else(|| {
                (field_set.is_all() && matches!(item.item_type.as_str(), "MOVIE" | "SERIES"))
                    .then_some("")
            });
        if let Some(official_rating) = official_rating {
            map.serialize_entry("OfficialRating", official_rating)?;
        }
        if field_set.is_all() && item.item_type == "SERIES" {
            map.serialize_entry("AirDays", EMPTY_STR_SLICE)?;
            map.serialize_entry("DisplayOrder", "Aired")?;
        }
        let status = nfo
            .filter(|_| field_set.includes(EmbyField::Status))
            .and_then(|nfo| nfo.status.as_deref())
            .or_else(|| {
                (field_set.is_all() && item.item_type == "SERIES")
                    .then_some(item.status.as_deref())
                    .flatten()
            });
        if let Some(status) = status {
            map.serialize_entry("Status", status)?;
        }
        if let Some(language) = nfo
            .filter(|_| field_set.includes(EmbyField::OriginalLanguage))
            .and_then(|nfo| nfo.original_language.as_deref())
        {
            map.serialize_entry("OriginalLanguage", language)?;
        }
        if field_set.is_all() {
            let file_name = emby_file_name_cow(item, default_source);
            map.serialize_entry("FileName", file_name.as_ref())?;
        }
        if field_set.is_all() && !is_folder {
            if let Some(source) = default_source {
                map.serialize_entry(
                    "PartCount",
                    &crate::application::catalog::catalog_source_part_count(
                        &item.media_sources,
                        source,
                    ),
                )?;
            }
            if let Some(width) = emby_video_stream_dimension(default_source, "Width") {
                map.serialize_entry("Width", &width)?;
            }
            if let Some(height) = emby_video_stream_dimension(default_source, "Height") {
                map.serialize_entry("Height", &height)?;
            }
        }
        if ((field_set.is_all() && !is_folder)
            || (!field_set.is_all()
                && (field_set.includes(EmbyField::Container)
                    || field_set.includes(EmbyField::MediaSources))))
            && let Some(container) = default_source
                .and_then(|source| source.container.as_deref())
                .map(emby_container_name)
        {
            map.serialize_entry("Container", container)?;
        }
        if ((field_set.is_all() && !is_folder)
            || (!field_set.is_all() && field_set.includes(EmbyField::Size)))
            && let Some(size) = default_source.and_then(|source| source.size)
        {
            map.serialize_entry("Size", &size)?;
        }
        if ((field_set.is_all() && !is_folder)
            || (!field_set.is_all()
                && (field_set.includes(EmbyField::Bitrate)
                    || field_set.includes(EmbyField::MediaSources))))
            && let Some(bitrate) = default_source.and_then(|source| source.bitrate)
        {
            map.serialize_entry("Bitrate", &bitrate)?;
        }
        if field_set.is_all() && item.item_type == "BOX_SET" {
            map.serialize_entry("CollectionType", "movies")?;
        }
        if field_set.is_all() && tags.poster.is_some() {
            map.serialize_entry("PrimaryImageItemId", &public_item_id)?;
        }
        if field_set.is_all() || is_season_or_episode {
            if let Some(series_id) = series_id.as_deref() {
                map.serialize_entry("SeriesId", series_id)?;
            }
            if let Some(series_name) = item.series_name.as_deref() {
                map.serialize_entry("SeriesName", series_name)?;
            }
            if let Some(tag) = tags.series_primary {
                map.serialize_entry("SeriesPrimaryImageTag", tag)?;
            }
            if let Some(season_name) = season_name.as_deref() {
                map.serialize_entry("SeasonName", season_name)?;
            }
            if let Some(series_id) = series_id.as_deref() {
                map.serialize_entry("ParentLogoItemId", series_id)?;
                map.serialize_entry("ParentBackdropItemId", series_id)?;
            }
            if let Some(index_number) = index_number {
                map.serialize_entry("IndexNumber", &index_number)?;
            }
        }
        if field_set.is_all() || item.item_type == "EPISODE" {
            if let Some(season_id) = season_id.as_deref() {
                map.serialize_entry("SeasonId", season_id)?;
            }
            if let Some(season_number) = item.season_number {
                map.serialize_entry("ParentIndexNumber", &season_number)?;
            }
            if let Some(episode_number) = item.episode_number {
                map.serialize_entry("Index", &episode_number)?;
            }
        }
        if field_set.includes(EmbyField::ProductionYear)
            && let Some(production_year) = item.production_year
        {
            map.serialize_entry("ProductionYear", &production_year)?;
        }
        if let Some(nfo) = nfo
            && field_set.includes(EmbyField::PremiereDate)
            && let Some(date) = nfo
                .premiered
                .as_deref()
                .or(nfo.release_date.as_deref())
                .or(nfo.aired.as_deref())
                .or(item.premiere_date.as_deref())
        {
            match emby_datetime_str(Some(date)) {
                Some(datetime) => map.serialize_entry("PremiereDate", datetime.as_ref())?,
                None => map.serialize_entry("PremiereDate", &None::<&str>)?,
            }
        } else if (field_set.includes(EmbyField::PremiereDate)
            || (item.item_type == "EPISODE" && field_set.includes(EmbyField::MediaSources)))
            && let Some(datetime) = emby_datetime_str(item.premiere_date.as_deref())
        {
            map.serialize_entry("PremiereDate", datetime.as_ref())?;
        }
        if let Some(nfo) = nfo
            && field_set.includes(EmbyField::EndDate)
            && let Some(date) = nfo.last_air_date.as_deref()
        {
            match emby_datetime_str(Some(date)) {
                Some(datetime) => map.serialize_entry("EndDate", datetime.as_ref())?,
                None => map.serialize_entry("EndDate", &None::<&str>)?,
            }
        }
        if field_set.includes(EmbyField::CommunityRating)
            && let Some(rating) = nfo.and_then(|nfo| nfo.rating).or(item.rating)
        {
            map.serialize_entry("CommunityRating", &rating)?;
        }
        if field_set.includes(EmbyField::Overview)
            && let Some(overview) = item.overview.as_deref()
        {
            map.serialize_entry("Overview", overview)?;
        }
        if field_set.includes(EmbyField::RunTimeTicks) {
            let nfo_runtime_ticks = nfo.and_then(|nfo| nfo.runtime).and_then(|runtime| {
                i64::from(runtime)
                    .checked_mul(60)
                    .and_then(|value| value.checked_mul(10_000_000))
            });
            if let Some(runtime_ticks) = nfo_runtime_ticks.or(base_runtime_ticks) {
                map.serialize_entry("RunTimeTicks", &runtime_ticks)?;
            }
        }
        let effective_child_count = self.child_count_override.or_else(|| {
            (field_set.is_all()
                || is_season_or_episode
                || field_set.includes(EmbyField::ChildCount))
            .then_some(child_count)
            .flatten()
        });
        if let Some(count) = effective_child_count {
            map.serialize_entry("ChildCount", &count)?;
        }
        let effective_recursive_item_count = self.recursive_item_count_override.or_else(|| {
            field_set
                .includes(EmbyField::RecursiveItemCount)
                .then_some(recursive_item_count)
                .flatten()
        });
        if let Some(count) = effective_recursive_item_count {
            map.serialize_entry("RecursiveItemCount", &count)?;
        }
        if item.item_type == "EPISODE" {
            if let Some(tag) = tags.series_logo {
                map.serialize_entry("ParentLogoImageTag", tag)?;
            }
            if let Some(tag) = tags.series_thumb {
                map.serialize_entry("ParentThumbImageTag", tag)?;
            }
            if let Some(series_id) = series_id.as_deref() {
                map.serialize_entry("ParentThumbItemId", series_id)?;
            }
        }
        if field_set.includes(EmbyField::PrimaryImageAspectRatio)
            && let Some(aspect_ratio) = self.options.primary_image_aspect_ratio
        {
            map.serialize_entry("PrimaryImageAspectRatio", &aspect_ratio)?;
        }

        let include_media_streams = !is_folder
            && (field_set.is_all()
                || field_set.includes(EmbyField::MediaStreams)
                || field_set.includes(EmbyField::MediaSources));
        if !is_folder && field_set.includes(EmbyField::MediaSources) {
            let include_chapters = field_set.includes(EmbyField::Chapters);
            map.serialize_entry(
                "MediaSources",
                &EmbyItemMediaSourcesSeq {
                    item,
                    public_item_id: &public_item_id,
                    include_media_streams,
                    include_chapters,
                    chapters_by_source: self.options.chapters_by_source,
                    preferred_source_id: self.preferred_source_id,
                },
            )?;
        }
        if !is_folder && self.options.include_top_level_media_streams {
            match default_source {
                Some(source) => map.serialize_entry(
                    "MediaStreams",
                    &EmbyMediaSourceStreamsSeq {
                        item_id: &item.id,
                        source,
                    },
                )?,
                None => map.serialize_entry("MediaStreams", EMPTY_STR_SLICE)?,
            }
        }
        if !is_folder && field_set.includes(EmbyField::Chapters) {
            let chapters = default_source
                .map(|source| {
                    EmbySourceChaptersView::from_source(source, self.options.chapters_by_source)
                })
                .unwrap_or(EmbySourceChaptersView::Empty);
            map.serialize_entry("Chapters", &chapters)?;
        }
        if let Some(actors) = self.people {
            map.serialize_entry(
                "People",
                &EmbyItemPeopleSeq {
                    actors,
                    nfo,
                    server_id: self.server_id,
                },
            )?;
        } else if !field_set.is_all() && field_set.includes(EmbyField::People) {
            // Catalog pages do not load the potentially large people snapshot;
            // preserve Emby's non-null collection contract for clients that
            // map this field eagerly. Full item details add the populated list.
            map.serialize_entry("People", EMPTY_STR_SLICE)?;
        }
        map.end()
    }
}

#[cfg(test)]
pub(in super::super) fn emby_catalog_item_json_with_state_and_aspect_ratio(
    item: &CatalogItem,
    server_id: &str,
    user_state: Option<&crate::storage::StoredUserItemState>,
    options: EmbyItemJsonOptions<'_>,
) -> Value {
    serde_json::to_value(EmbyCatalogItemView::new(
        item, server_id, user_state, options,
    ))
    .unwrap_or(Value::Null)
}

/// Lowercase hex encoder using a single pre-sized allocation instead of
/// per-byte `format!("{byte:02x}")` heap allocations on hot Emby DTO paths.
pub(super) fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Encodes `"{prefix}-{lower_hex(bytes)}"` in a single allocation.
pub(super) fn encode_lower_hex_with_prefix(prefix: &str, bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(prefix.len() + 1 + bytes.len() * 2);
    out.push_str(prefix);
    out.push('-');
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Stable, server-local identifier that mirrors Emby's per-item Etag. Emby uses
/// a content hash; Lux derives one from the item id so it stays stable across
/// requests without leaking library paths.
pub(in super::super) fn emby_item_etag(item_id: &str) -> String {
    encode_lower_hex(&Sha256::digest(item_id.as_bytes()))
}

/// Emby serializes timestamps as UTC with seven fractional digits, e.g.
/// `2026-03-29T17:51:26.0000000Z`. Lux stores unix seconds in user state.
pub(in super::super) fn emby_timestamp(unix_seconds: i64) -> Option<String> {
    let datetime = time::OffsetDateTime::from_unix_timestamp(unix_seconds).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.0000000Z",
        datetime.year(),
        u8::from(datetime.month()),
        datetime.day(),
        datetime.hour(),
        datetime.minute(),
        datetime.second(),
    ))
}

/// Emby exposes a display filename on every item DTO. Lux does not store source
/// file names, so derive a stable, harmless label from the title and container.
fn emby_file_name_cow<'a>(
    item: &'a CatalogItem,
    default_source: Option<&CatalogSource>,
) -> Cow<'a, str> {
    if matches!(
        item.item_type.as_str(),
        "SERIES" | "SEASON" | "BOX_SET" | "FOLDER"
    ) {
        return Cow::Borrowed(item.title.as_str());
    }
    let container = default_source
        .and_then(|source| source.container.as_deref())
        .filter(|value| !value.is_empty())
        .unwrap_or("strm");
    Cow::Owned(format!("{}.{}", item.title, container))
}

/// Emby clients use `mkv` for Matroska media, while ffprobe reports the
/// container as `matroska,webm`. Keep this normalization at the Emby boundary
/// and leave the stored probe value unchanged.
pub(in super::super) fn emby_container_name(container: &str) -> &str {
    if container.eq_ignore_ascii_case("matroska,webm") {
        "mkv"
    } else {
        container
    }
}

/// Emby's PlaybackInfo wire value for Matroska uses the `mkv` file extension.
/// Normalize all probe aliases so clients and external Emby proxies select
/// the standard `/Videos/.../stream.mkv` entrypoint.
pub(in super::super) fn emby_playback_container_name(container: &str) -> &str {
    if ["mkv", "matroska", "matroska,webm"]
        .iter()
        .any(|value| container.eq_ignore_ascii_case(value))
    {
        "mkv"
    } else {
        emby_container_name(container)
    }
}

/// Fallback path for Emby item DTOs. Authorized STRM DTOs replace this label
/// with the indexed `.strm` filesystem path; STRM media-source paths keep the
/// raw external playback target while local media sources use synthetic paths.
pub(in super::super) fn emby_safe_path(
    item: &CatalogItem,
    default_source: Option<&CatalogSource>,
) -> String {
    let title = &item.title;
    if matches!(
        item.item_type.as_str(),
        "SERIES" | "SEASON" | "BOX_SET" | "FOLDER"
    ) {
        return format!("/media/{}/{title}", item.library_id);
    }
    let container = if default_source.is_some_and(|source| source.source_kind == "STRM_URL") {
        "strm"
    } else {
        default_source
            .and_then(|source| source.container.as_deref())
            .filter(|value| !value.is_empty())
            .unwrap_or("strm")
    };
    format!("/media/{}/{title}.{container}", item.library_id)
}

fn emby_media_source_display_name(source: &CatalogSource) -> &str {
    // Emby clients display the media filename as the source label. Keep the
    // quality and edition labels available in their dedicated DTO fields and
    // use them only when no filename is available.
    source
        .file_name
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            source
                .edition_name
                .as_deref()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            source
                .quality_label
                .as_deref()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or("Default")
}

fn emby_safe_media_source_file_name(raw: &str) -> Option<&str> {
    raw.trim()
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !matches!(*value, "." | ".."))
}

fn emby_synthetic_media_source_path<'a>(
    scope_id: &str,
    source: &'a CatalogSource,
    preferred_fallback_label: Option<&str>,
) -> Option<Cow<'a, str>> {
    if source.source_kind != "LOCAL_FILE" {
        let external_url = source.external_url.as_deref()?;
        let trimmed = external_url.trim();
        let is_internal_scheme = trimmed
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("lux://"))
            || trimmed
                .get(..10)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("hexgate://"));
        if !is_internal_scheme {
            return Some(Cow::Borrowed(external_url));
        }
    }
    if let Some(file_name) = source
        .file_name
        .as_deref()
        .and_then(emby_safe_media_source_file_name)
    {
        return Some(Cow::Owned(format!("/media/{scope_id}/{file_name}")));
    }
    let label = preferred_fallback_label
        .and_then(emby_safe_media_source_file_name)
        .or_else(|| emby_safe_media_source_file_name(emby_media_source_display_name(source)))
        .unwrap_or("Default");
    let container = source
        .container
        .as_deref()
        .map(emby_playback_container_name)
        .filter(|value| {
            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
    if let Some(container) = container {
        let suffix = format!(".{container}");
        let already_suffixed = label
            .get(label.len().saturating_sub(suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(&suffix));
        if !already_suffixed {
            return Some(Cow::Owned(format!("/media/{scope_id}/{label}.{container}")));
        }
    }
    Some(Cow::Owned(format!("/media/{scope_id}/{label}")))
}

fn emby_safe_media_source_path_cow<'a>(
    item: &CatalogItem,
    source: &'a CatalogSource,
) -> Option<Cow<'a, str>> {
    emby_synthetic_media_source_path(&item.library_id, source, Some(item.title.as_str()))
}

/// Builds the Emby `MediaSourceInfo.Path` value for an item's media source.
///
/// STRM sources preserve their raw external target so downstream Emby 302
/// proxies continue to inspect the playback target directly. Local files have
/// no `external_url`, and emitting `null` causes strict Emby clients (such as
/// Filmly) to fail while deserializing episode and playback payloads. Reuse the
/// synthetic `/media/{library_id}/...` shape so host filesystem paths stay
/// hidden and unprobed local files never receive a misleading `.strm` suffix.
#[cfg(test)]
pub(in super::super) fn emby_safe_media_source_path(
    item: &CatalogItem,
    source: &CatalogSource,
) -> Option<String> {
    emby_safe_media_source_path_cow(item, source).map(Cow::into_owned)
}

/// Reads a video stream dimension (Width or Height) from the default source's
/// probe details, matching Emby's per-item Width/Height fields.
pub(in super::super) fn emby_video_stream_dimension(
    default_source: Option<&CatalogSource>,
    emby_key: &str,
) -> Option<i64> {
    let stream = default_source?
        .streams
        .iter()
        .find(|stream| stream.stream_type.eq_ignore_ascii_case("video"))?;
    let value = stream
        .details
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(emby_key))?
        .1;
    value.as_i64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<i64>().ok())
    })
}

pub(in super::super) async fn emby_primary_image_aspect_ratio(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
) -> Option<f64> {
    if let Some((width, height)) = state
        .catalog()
        .find_primary_image_dimensions(item_id)
        .await
        .ok()?
        && width > 0
        && height > 0
    {
        return Some(f64::from(width) / f64::from(height));
    }

    let images = state.images();
    let image = images
        .resolve(principal, item_id, "POSTER", 0)
        .await
        .ok()??;
    let dimensions = read_image_dimensions(&image.path).await?;
    let width = dimensions.0;
    let height = dimensions.1;
    if width <= 0 || height <= 0 {
        return None;
    }
    let _ = state
        .catalog()
        .set_item_image_dimensions(item_id, "POSTER", 0, width, height)
        .await;
    Some(f64::from(width) / f64::from(height))
}

fn emby_datetime_str(value: Option<&str>) -> Option<Cow<'_, str>> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains('T') {
        Some(Cow::Borrowed(value))
    } else {
        Some(Cow::Owned(format!("{value}T00:00:00.0000000Z")))
    }
}

pub(in super::super) fn emby_provider_ids(
    provider_ids: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if provider_ids.is_empty() {
        return BTreeMap::new();
    }
    crate::application::metadata::normalize_provider_ids(provider_ids)
        .into_iter()
        .map(|(name, value)| {
            let mapped = match name.as_str() {
                "tmdb" => "Tmdb",
                "tvdb" => "Tvdb",
                "imdb" => "Imdb",
                _ => name.as_str(),
            };
            (mapped.to_owned(), value)
        })
        .collect()
}

#[cfg(test)]
pub(in super::super) fn emby_media_source_json_with_resolver(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
) -> Value {
    emby_media_source_json_with_resolver_and_chapters(
        item_id,
        source,
        include_media_streams,
        strm_resolver_available,
        true,
    )
}

pub(in super::super) fn emby_item_runtime_ticks(
    item: &crate::application::catalog::CatalogItem,
) -> Option<i64> {
    item.runtime_ticks
        .filter(|ticks| *ticks > 0)
        .or_else(|| {
            item.media_sources
                .iter()
                .find(|source| source.is_default)
                .and_then(|source| source.duration_ticks)
                .filter(|ticks| *ticks > 0)
        })
        .or_else(|| {
            item.media_sources
                .iter()
                .find_map(|source| source.duration_ticks)
                .filter(|ticks| *ticks > 0)
        })
}

pub(in super::super) fn emby_source_runtime_ticks(
    item: &crate::application::catalog::CatalogItem,
    source: &crate::application::catalog::CatalogSource,
) -> Option<i64> {
    source
        .duration_ticks
        .filter(|ticks| *ticks > 0)
        .or_else(|| emby_item_runtime_ticks(item))
}

struct EmbyMediaSourceStreamsSeq<'a> {
    item_id: &'a str,
    source: &'a CatalogSource,
}

impl Serialize for EmbyMediaSourceStreamsSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.source.streams.len()))?;
        for stream in &self.source.streams {
            seq.serialize_element(&EmbyMediaSourceStreamView::new(
                self.item_id,
                self.source,
                stream,
            ))?;
        }
        seq.end()
    }
}

pub(super) struct EmbyMediaSourceView<'a> {
    item_id: &'a str,
    public_item_id: Option<&'a str>,
    source: &'a CatalogSource,
    media_source_path: Option<Cow<'a, str>>,
    runtime_ticks: Option<i64>,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
    chapters_by_source: Option<&'a HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
}

#[cfg(test)]
impl<'a> EmbyMediaSourceView<'a> {
    pub(super) fn for_resolver_test(
        item_id: &'a str,
        source: &'a CatalogSource,
        include_media_streams: bool,
        strm_resolver_available: bool,
        include_chapters: bool,
    ) -> Self {
        let public_item_id = emby_public_id(item_id);
        let media_source_path = emby_synthetic_media_source_path(&public_item_id, source, None);
        Self {
            item_id,
            public_item_id: None,
            source,
            media_source_path,
            runtime_ticks: source.duration_ticks,
            include_media_streams,
            strm_resolver_available,
            include_chapters,
            chapters_by_source: None,
        }
    }
}

impl Serialize for EmbyMediaSourceView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let source = self.source;
        let public_item_id = match self.public_item_id {
            Some(id) => Cow::Borrowed(id),
            None => Cow::Owned(emby_public_id(self.item_id)),
        };
        let strm_target_kind = (source.source_kind == "STRM_URL").then(|| {
            source
                .external_url
                .as_deref()
                .map(classify_strm_target)
                .map_or(StrmTargetKind::Empty, |target| target.kind)
        });
        // External Emby proxies consume the raw Path for both URL and path STRM
        // targets. Keep their wire representation identical while preserving the
        // URL resolver as Lux's direct-play fallback when no proxy takes over.
        let is_proxy_compatible_strm_target = emby_source_needs_proxy_identity(source);
        let is_resolver_target = self.strm_resolver_available
            && matches!(
                strm_target_kind,
                Some(StrmTargetKind::Smb | StrmTargetKind::Ftp | StrmTargetKind::Plugin)
            );
        let direct_stream_url = if source.source_kind == "LOCAL_FILE"
            || is_proxy_compatible_strm_target
            || is_resolver_target
        {
            Some(emby_media_source_stream_url(self.item_id, source))
        } else {
            None
        };
        let is_remote_playback =
            is_resolver_target || matches!(strm_target_kind, Some(StrmTargetKind::Url));
        let is_playable = source.source_kind == "LOCAL_FILE"
            || is_proxy_compatible_strm_target
            || is_remote_playback;
        let default_audio_stream_index = source
            .streams
            .iter()
            .find(|stream| stream.stream_type == "AUDIO" && stream.is_default)
            .or_else(|| {
                source
                    .streams
                    .iter()
                    .find(|stream| stream.stream_type == "AUDIO")
            })
            .map(|stream| stream.index)
            .unwrap_or(-1);
        let media_source_name = emby_media_source_display_name(source);
        let container = source
            .container
            .as_deref()
            .map(emby_playback_container_name);

        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry(
            "Id",
            &emby_public_source_id(&source.id, &source.source_kind),
        )?;
        map.serialize_entry("ItemId", public_item_id.as_ref())?;
        map.serialize_entry("Name", media_source_name)?;
        map.serialize_entry("Edition", &source.edition_name)?;
        map.serialize_entry("Quality", &source.quality_label)?;
        map.serialize_entry("VideoType", &source.quality_label)?;
        map.serialize_entry("Container", &container)?;
        map.serialize_entry("Size", &source.size)?;
        map.serialize_entry("Bitrate", &source.bitrate)?;
        map.serialize_entry("RunTimeTicks", &self.runtime_ticks)?;
        map.serialize_entry("Path", &self.media_source_path.as_deref())?;
        map.serialize_entry("IsDefault", &source.is_default)?;
        map.serialize_entry("Protocol", if is_remote_playback { "Http" } else { "File" })?;
        map.serialize_entry("Type", "Default")?;
        map.serialize_entry("IsRemote", &is_remote_playback)?;
        map.serialize_entry("SupportsDirectPlay", &is_playable)?;
        map.serialize_entry("SupportsDirectStream", &is_playable)?;
        map.serialize_entry(
            "SupportsProbing",
            &(!source.probe_status.eq_ignore_ascii_case("FAILED")),
        )?;
        // Emby advertises transcoding capability for external URL/path STRM
        // sources even when the external playback proxy owns the actual
        // fallback. Lux still does not create a local HLS session for these
        // sources; the capability bit keeps the external Emby contract
        // compatible with the upstream response.
        map.serialize_entry("SupportsTranscoding", &is_proxy_compatible_strm_target)?;
        map.serialize_entry("DirectStreamUrl", &direct_stream_url)?;
        // Android clients deserialize this compatibility field as a number,
        // even while a source is waiting for media probing and has no audio
        // stream yet. Keep the wire type numeric without selecting a video
        // stream as audio.
        map.serialize_entry("DefaultAudioStreamIndex", &default_audio_stream_index)?;
        map.serialize_entry("Formats", EMPTY_STR_SLICE)?;
        map.serialize_entry("HasMixedProtocols", &false)?;
        map.serialize_entry("IsInfiniteStream", &false)?;
        map.serialize_entry("ReadAtNativeFramerate", &false)?;
        map.serialize_entry("RequiredHttpHeaders", &EmptyObject)?;
        map.serialize_entry("RequiresClosing", &false)?;
        map.serialize_entry("RequiresOpening", &false)?;
        map.serialize_entry("RequiresLooping", &false)?;
        // Some Android clients use an independent media request stack and
        // drop the Emby auth headers sent to PlaybackInfo. This standard Emby
        // flag tells them to append the current API key to the direct URL,
        // while keeping the long-lived token out of the response URL itself.
        map.serialize_entry("AddApiKeyToDirectStreamUrl", &true)?;
        if self.include_chapters {
            map.serialize_entry(
                "Chapters",
                &EmbySourceChaptersView::from_source(source, self.chapters_by_source),
            )?;
        }
        if self.include_media_streams {
            map.serialize_entry(
                "MediaStreams",
                &EmbyMediaSourceStreamsSeq {
                    item_id: self.item_id,
                    source,
                },
            )?;
        }
        map.end()
    }
}

pub(in super::super) fn emby_media_source_json_for_item(
    item: &CatalogItem,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
) -> Value {
    let media_source_path = emby_safe_media_source_path_cow(item, source);
    emby_media_source_json_with_path(
        &item.id,
        source,
        media_source_path,
        include_media_streams,
        strm_resolver_available,
        include_chapters,
        None,
    )
}

#[cfg(test)]
pub(in super::super) fn emby_media_source_json_with_resolver_and_chapters(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
) -> Value {
    let public_item_id = emby_public_id(item_id);
    let media_source_path = emby_synthetic_media_source_path(&public_item_id, source, None);
    emby_media_source_json_with_path(
        item_id,
        source,
        media_source_path,
        include_media_streams,
        strm_resolver_available,
        include_chapters,
        None,
    )
}

fn emby_media_source_json_with_path(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    media_source_path: Option<Cow<'_, str>>,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
    chapters_by_source: Option<&HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
) -> Value {
    serde_json::to_value(EmbyMediaSourceView {
        item_id,
        public_item_id: None,
        source,
        media_source_path,
        runtime_ticks: source.duration_ticks,
        include_media_streams,
        strm_resolver_available,
        include_chapters,
        chapters_by_source,
    })
    .unwrap_or(Value::Null)
}

pub(in super::super) fn emby_source_needs_strm_resolver(
    source: &crate::application::catalog::CatalogSource,
) -> bool {
    source.source_kind == "STRM_URL"
        && source.external_url.as_deref().is_some_and(|target| {
            matches!(
                classify_strm_target(target).kind,
                StrmTargetKind::Smb | StrmTargetKind::Ftp | StrmTargetKind::Plugin
            )
        })
}

pub(in super::super) fn emby_media_source_stream_url(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
) -> String {
    emby_media_source_stream_url_parts(
        item_id,
        &source.id,
        &source.source_kind,
        source.container.as_deref(),
    )
}

pub(in super::super) fn emby_media_source_stream_url_parts(
    item_id: &str,
    source_id: &str,
    source_kind: &str,
    container: Option<&str>,
) -> String {
    let item_id = emby_public_id(item_id);
    let stream_suffix = container
        .map(emby_container_name)
        .filter(|container| !(source_kind == "STRM_URL" && container.eq_ignore_ascii_case("strm")))
        .filter(|container| {
            !container.is_empty() && container.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .map(|container| format!(".{container}"))
        .unwrap_or_default();
    let source_id = emby_public_source_id(source_id, source_kind);
    format!("/Videos/{item_id}/stream{stream_suffix}?MediaSourceId={source_id}")
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn emby_signed_direct_stream_url(
    service: &WebPlaybackSessionService,
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    user: &UserRecord,
    play_session_id: &str,
    expires_at: i64,
    api_key: Option<&str>,
    device_id: &str,
) -> Option<String> {
    emby_signed_direct_stream_url_parts(
        service,
        item_id,
        EmbyStreamSourceParts {
            id: &source.id,
            kind: &source.source_kind,
            container: source.container.as_deref(),
        },
        user,
        play_session_id,
        expires_at,
        api_key,
        device_id,
    )
}

/// The source fields an Emby stream URL is built from.
pub(in super::super) struct EmbyStreamSourceParts<'a> {
    pub(in super::super) id: &'a str,
    pub(in super::super) kind: &'a str,
    pub(in super::super) container: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn emby_signed_direct_stream_url_parts(
    service: &WebPlaybackSessionService,
    item_id: &str,
    source: EmbyStreamSourceParts<'_>,
    user: &UserRecord,
    play_session_id: &str,
    expires_at: i64,
    api_key: Option<&str>,
    device_id: &str,
) -> Option<String> {
    let user_id = user.id.to_string();
    let signature = service.sign_emby_direct_stream_v2(
        &user_id,
        user.is_admin,
        item_id,
        source.id,
        play_session_id,
        expires_at,
    )?;
    let mut url =
        emby_media_source_stream_url_parts(item_id, source.id, source.kind, source.container);
    // Emby's standard video endpoint requires the PlaybackInfo session ID and
    // uses `static=true` to select direct streaming. External proxies use the
    // same context to associate the independent media request with playback.
    if !device_id.is_empty() && !device_id.eq_ignore_ascii_case("unknown") {
        url.push_str("&DeviceId=");
        url.push_str(&percent_encode_filename(device_id));
    }
    url.push_str("&PlaySessionId=");
    url.push_str(&percent_encode_filename(play_session_id));
    url.push_str("&static=true");
    if let Some(api_key) = api_key.filter(|api_key| !api_key.is_empty()) {
        // Some clients advertise AddApiKeyToDirectStreamUrl but drop the
        // token on their independent media request. External proxies need
        // the token to map the request back to the proxy user before
        // resolving a STRM.
        url.push_str("&api_key=");
        url.push_str(&percent_encode_filename(api_key));
    }
    // Some external Emby proxies use the standard UserId query parameter as
    // their local username/identity lookup key. Lux's UUID is intentionally
    // kept in the signed ticket; the login name is only an untrusted proxy
    // hint and never authorizes the Lux request.
    url.push_str("&UserId=");
    url.push_str(&percent_encode_filename(&user.username_normalized));
    url.push_str("&luxPlaybackUserId=");
    url.push_str(&percent_encode_filename(&user_id));
    url.push_str("&luxPlaybackAdmin=");
    url.push_str(if user.is_admin { "1" } else { "0" });
    url.push_str("&luxPlaybackTicketVersion=");
    url.push_str(EMBY_DIRECT_STREAM_TICKET_VERSION);
    url.push_str("&luxPlaybackExpires=");
    url.push_str(&expires_at.to_string());
    url.push_str("&luxPlaybackSignature=");
    url.push_str(&percent_encode_filename(&signature));
    Some(url)
}

struct EmbyChapterView<'a> {
    start_position_ticks: i64,
    name: Option<&'a str>,
    marker_type: &'a str,
    chapter_index: i64,
}

impl Serialize for EmbyChapterView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let name = self.name.filter(|name| !name.is_empty());
        let mut map = serializer.serialize_map(Some(3 + usize::from(name.is_some())))?;
        map.serialize_entry("StartPositionTicks", &self.start_position_ticks)?;
        map.serialize_entry(
            "MarkerType",
            match self.marker_type {
                "INTRO_START" => "IntroStart",
                "INTRO_END" => "IntroEnd",
                "CREDITS_START" => "CreditsStart",
                _ => "Chapter",
            },
        )?;
        map.serialize_entry("ChapterIndex", &self.chapter_index)?;
        if let Some(name) = name {
            map.serialize_entry("Name", name)?;
        }
        map.end()
    }
}

enum EmbySourceChaptersView<'a> {
    Stored(&'a [crate::storage::StoredMediaChapter]),
    Catalog(&'a [crate::application::catalog::CatalogChapter]),
    Empty,
}

impl<'a> EmbySourceChaptersView<'a> {
    fn from_source(
        source: &'a crate::application::catalog::CatalogSource,
        chapters_by_source: Option<&'a HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
    ) -> Self {
        match chapters_by_source {
            Some(by_source) => match by_source.get(&source.id) {
                Some(chapters) => Self::Stored(chapters.as_slice()),
                None => Self::Empty,
            },
            None => Self::Catalog(source.chapters.as_slice()),
        }
    }
}

impl Serialize for EmbySourceChaptersView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Stored(chapters) => {
                let mut seq = serializer.serialize_seq(Some(chapters.len()))?;
                for chapter in *chapters {
                    seq.serialize_element(&EmbyChapterView {
                        start_position_ticks: chapter.start_position_ticks,
                        name: chapter.name.as_deref(),
                        marker_type: &chapter.marker_type,
                        chapter_index: chapter.chapter_index,
                    })?;
                }
                seq.end()
            }
            Self::Catalog(chapters) => {
                let mut seq = serializer.serialize_seq(Some(chapters.len()))?;
                for chapter in *chapters {
                    seq.serialize_element(&EmbyChapterView {
                        start_position_ticks: chapter.start_position_ticks,
                        name: chapter.name.as_deref(),
                        marker_type: &chapter.marker_type,
                        chapter_index: chapter.chapter_index,
                    })?;
                }
                seq.end()
            }
            Self::Empty => serializer.serialize_seq(Some(0))?.end(),
        }
    }
}

pub(in super::super) fn is_http_strm_target(value: &str) -> bool {
    matches!(classify_strm_target(value).kind, StrmTargetKind::Url)
}

pub(in super::super) fn normalize_strm_http_location(value: &str) -> Option<HeaderValue> {
    if value.is_ascii() {
        return HeaderValue::from_str(value).ok();
    }
    if !is_http_strm_target(value) {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    HeaderValue::from_str(url.as_str()).ok()
}

/// Emby's `MediaType` is only set for playable items.
pub(super) fn emby_media_type(item_type: &str) -> Option<&'static str> {
    match item_type {
        "MOVIE" | "EPISODE" | "UNRESOLVED" | "VIDEO" => Some("Video"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        emby_item_etag, emby_provider_ids, encode_lower_hex, encode_lower_hex_with_prefix,
    };
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    #[test]
    fn emby_provider_ids_prefers_canonical_lowercase_key_over_mixed_case_duplicates() {
        let input = BTreeMap::from([
            ("Tmdb".to_owned(), "32798".to_owned()),
            ("tmdb".to_owned(), "91097".to_owned()),
            ("IMDB".to_owned(), "tt2".to_owned()),
            ("imdb".to_owned(), "tt1".to_owned()),
            ("Tvdb".to_owned(), "362356".to_owned()),
        ]);
        assert_eq!(
            emby_provider_ids(&input),
            BTreeMap::from([
                ("Imdb".to_owned(), "tt1".to_owned()),
                ("Tmdb".to_owned(), "91097".to_owned()),
                ("Tvdb".to_owned(), "362356".to_owned()),
            ])
        );
        assert!(emby_provider_ids(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn lower_hex_encoders_match_sha256_etag_and_prefixed_ids() {
        assert_eq!(encode_lower_hex(&[0x00, 0x0a, 0xfe, 0x9b]), "000afe9b");
        assert_eq!(
            encode_lower_hex_with_prefix("genre", b"sci-fi"),
            "genre-7363692d6669"
        );
        let expected_etag = Sha256::digest(b"item-42")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(emby_item_etag("item-42"), expected_etag);
    }

    #[test]
    fn emby_synthetic_media_source_path_sanitizes_hexgate_protocol_urls() {
        use super::emby_synthetic_media_source_path;
        use crate::application::catalog::CatalogSource;

        let make_source = |external_url: &str| CatalogSource {
            id: "src-1".to_owned(),
            source_kind: "STRM_URL".to_owned(),
            file_name: Some("Dune.mkv".to_owned()),
            container: Some("mkv".to_owned()),
            size: None,
            external_url: Some(external_url.to_owned()),
            edition_name: None,
            quality_label: None,
            bitrate: None,
            duration_ticks: None,
            is_default: true,
            probe_status: "READY".to_owned(),
            streams: Vec::new(),
            chapters: Vec::new(),
        };

        let lux_internal = make_source("lux://strm/api/302?storage=115&pick_code=abc");
        assert_eq!(
            emby_synthetic_media_source_path("item-1", &lux_internal, None).as_deref(),
            Some("/media/item-1/Dune.mkv")
        );

        let internal = make_source("hexgate://strm/api/302?storage=115&pick_code=abc");
        assert_eq!(
            emby_synthetic_media_source_path("item-1", &internal, None).as_deref(),
            Some("/media/item-1/Dune.mkv")
        );

        let external = make_source("https://cdn.example.com/movies/Dune.mkv");
        assert_eq!(
            emby_synthetic_media_source_path("item-1", &external, None).as_deref(),
            Some("https://cdn.example.com/movies/Dune.mkv")
        );
    }
}
