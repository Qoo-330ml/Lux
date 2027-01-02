use super::*;

/// Emby 条目列表端点共用的查询参数（`/Items`、`/Users/{id}/Items` 及其
/// `Resume`/`Latest`/`NextUp`、`/Shows/{id}/Episodes`、`/Shows/{id}/Seasons`）。
///
/// Emby 本身是 ASP.NET，查询绑定不区分大小写，客户端因此各有各的拼写：Hills/Yamby 发
/// `ParentId`/`IncludeItemTypes`，Entryway 1.0.18 的 Emby 适配层发
/// `parentId`/`includeItemTypes`/`limit`/`startIndex`/`fields`。只有 `rename` 的 serde 字段会
/// **静默丢弃** camelCase 键：媒体库范围、类型过滤和分页同时失效，而且返回 200，客户端无从察觉
/// （LUX-914）。所以每个改名的字段都带 camelCase `alias`，两种拼写必须完全等价。
#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyItemsQuery {
    #[serde(
        rename = "api_key",
        alias = "apiKey",
        alias = "ApiKey",
        alias = "X-Emby-Token",
        alias = "x-emby-token",
        alias = "X-MediaBrowser-Token",
        alias = "x-media-browser-token",
        default
    )]
    pub(in super::super) api_key: Option<String>,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(in super::super) user_id: Option<String>,
    #[serde(rename = "SeriesId", alias = "seriesId", default)]
    pub(in super::super) series_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    pub(in super::super) parent_id: Option<String>,
    #[serde(rename = "Ids", alias = "ids", default)]
    pub(in super::super) ids: Option<String>,
    #[serde(rename = "AnyProviderIdEquals", alias = "anyProviderIdEquals", default)]
    pub(in super::super) any_provider_id_equals: Option<String>,
    #[serde(rename = "IncludeItemTypes", alias = "includeItemTypes", default)]
    pub(in super::super) include_item_types: Option<String>,
    #[serde(rename = "ExcludeItemTypes", alias = "excludeItemTypes", default)]
    pub(in super::super) exclude_item_types: Option<String>,
    #[serde(rename = "SeasonId", alias = "seasonId", default)]
    pub(in super::super) season_id: Option<String>,
    #[serde(rename = "SearchTerm", alias = "searchTerm", default)]
    pub(in super::super) search_term: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) limit: Option<i64>,
    #[serde(
        rename = "IsPlayed",
        alias = "isPlayed",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) is_played: Option<bool>,
    #[serde(
        rename = "IsFavorite",
        alias = "isFavorite",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) is_favorite: Option<bool>,
    #[serde(rename = "Filters", alias = "filters", default)]
    pub(in super::super) filters: Option<String>,
    #[serde(
        rename = "MinDateLastSaved",
        alias = "minDateLastSaved",
        default,
        deserialize_with = "deserialize_optional_emby_timestamp"
    )]
    pub(in super::super) min_date_last_saved: Option<i64>,
    #[serde(rename = "Years", alias = "years", default)]
    pub(in super::super) years: Option<String>,
    /// Emby separates several values with `|`; an item matches when it has any of them.
    #[serde(rename = "Genres", alias = "genres", default)]
    pub(in super::super) genres: Option<String>,
    #[serde(rename = "GenreIds", alias = "genreIds", default)]
    pub(in super::super) genre_ids: Option<String>,
    #[serde(rename = "Studios", alias = "studios", default)]
    pub(in super::super) studios: Option<String>,
    #[serde(rename = "StudioIds", alias = "studioIds", default)]
    pub(in super::super) studio_ids: Option<String>,
    #[serde(rename = "Tags", alias = "tags", default)]
    pub(in super::super) tags: Option<String>,
    #[serde(rename = "TagIds", alias = "tagIds", default)]
    pub(in super::super) tag_ids: Option<String>,
    #[serde(rename = "OfficialRatings", alias = "officialRatings", default)]
    pub(in super::super) official_ratings: Option<String>,
    #[serde(rename = "PersonIds", alias = "personIds", default)]
    pub(in super::super) person_ids: Option<String>,
    #[serde(rename = "Person", alias = "person", default)]
    pub(in super::super) person: Option<String>,
    #[serde(rename = "NameStartsWith", alias = "nameStartsWith", default)]
    pub(in super::super) name_starts_with: Option<String>,
    #[serde(
        rename = "NameStartsWithOrGreater",
        alias = "nameStartsWithOrGreater",
        default
    )]
    pub(in super::super) name_starts_with_or_greater: Option<String>,
    #[serde(rename = "NameLessThan", alias = "nameLessThan", default)]
    pub(in super::super) name_less_than: Option<String>,
    #[serde(rename = "SortBy", alias = "sortBy", default)]
    pub(in super::super) sort_by: Option<String>,
    #[serde(rename = "SortOrder", alias = "sortOrder", default)]
    pub(in super::super) sort_order: Option<String>,
    #[serde(rename = "Fields", alias = "fields", default)]
    pub(in super::super) fields: Option<String>,
    #[serde(
        rename = "GroupItems",
        alias = "groupItems",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) group_items: Option<bool>,
    #[serde(
        rename = "EnableTotalRecordCount",
        alias = "enableTotalRecordCount",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) enable_total_record_count: Option<bool>,
    #[serde(
        rename = "Recursive",
        alias = "recursive",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) recursive: Option<bool>,
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyItemCountsQuery {
    #[serde(
        rename = "api_key",
        alias = "apiKey",
        alias = "ApiKey",
        alias = "X-Emby-Token",
        alias = "x-emby-token",
        alias = "X-MediaBrowser-Token",
        alias = "x-media-browser-token",
        default
    )]
    pub(in super::super) api_key: Option<String>,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(in super::super) user_id: Option<String>,
    #[serde(
        rename = "IsFavorite",
        alias = "isFavorite",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) is_favorite: Option<bool>,
}

/// Shared body of the blank-tolerant query helpers: an empty or whitespace-only value means the
/// client sent no value at all, so it deserializes to `None`. Any other value must parse, and a
/// parse failure stays a deserialization error (which the `Query` extractor answers with `400`).
fn blank_optional_value<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => value.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

/// Reads an optional boolean query value, treating an empty or whitespace-only value as absent.
pub(in super::super) fn deserialize_optional_bool<'de, D>(
    deserializer: D,
) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    blank_optional_value(deserializer)
}

/// Reads an optional `i64` query value, treating an empty or whitespace-only value as absent.
///
/// Emby clients spell "no explicit value" as `Limit=`/`StartIndex=` when a filter panel is opened
/// without a paging choice; rejecting that with `400` emptied the Hills media library filter panel
/// (see `docs/reviews/2026-11-06-hills-yamby-capture.md`). A non-empty value must still parse, so
/// `Limit=abc`, `Limit=1.5` and negative offsets keep answering `400` exactly as before. This is
/// the numeric counterpart of [`deserialize_optional_bool`] and shares its rule.
pub(in super::super) fn deserialize_optional_i64<'de, D>(
    deserializer: D,
) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    blank_optional_value(deserializer)
}

/// `i32` variant of [`deserialize_optional_i64`], for `Index`-style query values.
pub(in super::super) fn deserialize_optional_i32<'de, D>(
    deserializer: D,
) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    blank_optional_value(deserializer)
}

fn deserialize_optional_emby_timestamp<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    let Some(value) = value.map(|value| value.trim().to_owned()) else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    time::OffsetDateTime::parse(&value, &time::format_description::well_known::Rfc3339)
        .map(|timestamp| Some(timestamp.unix_timestamp()))
        .map_err(serde::de::Error::custom)
}

/// Converts an internal UUID to the decimal string used by the Emby
/// compatibility surface. Keeping this as a reversible representation avoids
/// a database mapping table while allowing external proxies that only accept
/// numeric item ids to correlate playback requests.
pub(in super::super) fn emby_public_id(id: &str) -> String {
    let id = id.trim();
    id.parse::<Uuid>()
        .map(|uuid| uuid.as_u128().to_string())
        .unwrap_or_else(|_| id.to_owned())
}

/// Resolves an Emby-compatible decimal id back to the internal UUID string.
/// Historical UUID ids remain valid, and non-item identifiers are left alone
/// so callers can still use this helper at an Emby item boundary only.
pub(in super::super) fn emby_internal_id(id: &str) -> String {
    let id = id.trim();
    if !id.is_empty()
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(value) = id.parse::<u128>()
    {
        return Uuid::from_u128(value).to_string();
    }
    id.to_owned()
}

/// Emby media source ids are 32 lowercase hex characters. External playback proxies
/// (QMediaSync's Emby302, NextEmby, Qmby, emby2Alist) validate that shape and reject longer ids, so
/// STRM sources expose the internal UUID without hyphens. The mapping is a reversible bijection, so
/// no lookup table is needed and a UUID keeps resolving after the switch. Local files keep the
/// internal UUID: their identifiers only ever reach Lux's own HLS/transcoding code, and leaving
/// them untouched keeps that surface stable.
pub(in super::super) fn emby_public_source_id(id: &str, source_kind: &str) -> String {
    let id = id.trim();
    if !source_kind.eq_ignore_ascii_case("STRM_URL") {
        return id.to_owned();
    }
    id.parse::<Uuid>()
        .map(|uuid| uuid.simple().to_string())
        .unwrap_or_else(|_| id.to_owned())
}

/// Resolves an Emby media source id back to the stored identifier. The 32 hex public form and the
/// historical UUID both resolve, so signed URLs issued before an upgrade, cached PlaybackInfo
/// payloads and clients that got a UUID from `/Sessions` stay valid.
pub(in super::super) fn emby_internal_source_id(id: &str) -> String {
    let id = id.trim();
    if id.len() == 32
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && let Ok(uuid) = Uuid::parse_str(id)
    {
        return uuid.to_string();
    }
    id.to_owned()
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) enum EmbyField {
    BasicSyncInfo = 0,
    BackdropImageTags = 1,
    BirthDate = 2,
    Bitrate = 3,
    CanDelete = 4,
    CanDownload = 5,
    Chapters = 6,
    ChildCount = 7,
    CommunityRating = 8,
    Container = 9,
    DateCreated = 10,
    DateLastSaved = 11,
    DateModified = 12,
    DeathDate = 13,
    EndDate = 14,
    ExternalUrls = 15,
    GenreItems = 16,
    Genres = 17,
    HomePageUrl = 18,
    ImageTags = 19,
    KnownForDepartment = 20,
    MediaSources = 21,
    MediaStreams = 22,
    OfficialRating = 23,
    OriginalLanguage = 24,
    Overview = 25,
    Path = 26,
    People = 27,
    PlaceOfBirth = 28,
    PremiereDate = 29,
    PrimaryImageAspectRatio = 30,
    PrimaryImageItemId = 31,
    PrimaryImageTag = 32,
    ProductionLocations = 33,
    ProductionYear = 34,
    ProviderIds = 35,
    RecursiveItemCount = 36,
    RemoteTrailers = 37,
    Role = 38,
    RunTimeTicks = 39,
    Size = 40,
    Status = 41,
    Studios = 42,
    Taglines = 43,
    Tags = 44,
}

impl EmbyField {
    const fn bit(self) -> u64 {
        1_u64 << (self as u8)
    }

    fn from_name(raw: &str) -> Option<Self> {
        // Dispatch by byte length first so each comma-separated token touches at most a few
        // ASCII case-insensitive comparisons with zero heap allocations.
        match raw.len() {
            4 => {
                if raw.eq_ignore_ascii_case("Path") {
                    Some(Self::Path)
                } else if raw.eq_ignore_ascii_case("Role") {
                    Some(Self::Role)
                } else if raw.eq_ignore_ascii_case("Size") {
                    Some(Self::Size)
                } else if raw.eq_ignore_ascii_case("Tags") {
                    Some(Self::Tags)
                } else {
                    None
                }
            }
            6 => {
                if raw.eq_ignore_ascii_case("Genres") {
                    Some(Self::Genres)
                } else if raw.eq_ignore_ascii_case("People") {
                    Some(Self::People)
                } else if raw.eq_ignore_ascii_case("Status") {
                    Some(Self::Status)
                } else {
                    None
                }
            }
            7 => {
                if raw.eq_ignore_ascii_case("Bitrate") {
                    Some(Self::Bitrate)
                } else if raw.eq_ignore_ascii_case("EndDate") {
                    Some(Self::EndDate)
                } else if raw.eq_ignore_ascii_case("Studios") {
                    Some(Self::Studios)
                } else {
                    None
                }
            }
            8 => {
                if raw.eq_ignore_ascii_case("Chapters") {
                    Some(Self::Chapters)
                } else if raw.eq_ignore_ascii_case("Overview") {
                    Some(Self::Overview)
                } else if raw.eq_ignore_ascii_case("Taglines") {
                    Some(Self::Taglines)
                } else {
                    None
                }
            }
            9 => {
                if raw.eq_ignore_ascii_case("BirthDate") {
                    Some(Self::BirthDate)
                } else if raw.eq_ignore_ascii_case("CanDelete") {
                    Some(Self::CanDelete)
                } else if raw.eq_ignore_ascii_case("Container") {
                    Some(Self::Container)
                } else if raw.eq_ignore_ascii_case("DeathDate") {
                    Some(Self::DeathDate)
                } else if raw.eq_ignore_ascii_case("ImageTags") {
                    Some(Self::ImageTags)
                } else {
                    None
                }
            }
            10 => {
                if raw.eq_ignore_ascii_case("ChildCount") {
                    Some(Self::ChildCount)
                } else if raw.eq_ignore_ascii_case("GenreItems") {
                    Some(Self::GenreItems)
                } else {
                    None
                }
            }
            11 => {
                if raw.eq_ignore_ascii_case("CanDownload") {
                    Some(Self::CanDownload)
                } else if raw.eq_ignore_ascii_case("DateCreated") {
                    Some(Self::DateCreated)
                } else if raw.eq_ignore_ascii_case("HomePageUrl") {
                    Some(Self::HomePageUrl)
                } else if raw.eq_ignore_ascii_case("ProviderIds") {
                    Some(Self::ProviderIds)
                } else {
                    None
                }
            }
            12 => {
                if raw.eq_ignore_ascii_case("DateModified") {
                    Some(Self::DateModified)
                } else if raw.eq_ignore_ascii_case("ExternalUrls") {
                    Some(Self::ExternalUrls)
                } else if raw.eq_ignore_ascii_case("MediaSources") {
                    Some(Self::MediaSources)
                } else if raw.eq_ignore_ascii_case("MediaStreams") {
                    Some(Self::MediaStreams)
                } else if raw.eq_ignore_ascii_case("PlaceOfBirth") {
                    Some(Self::PlaceOfBirth)
                } else if raw.eq_ignore_ascii_case("PremiereDate") {
                    Some(Self::PremiereDate)
                } else if raw.eq_ignore_ascii_case("RunTimeTicks") {
                    Some(Self::RunTimeTicks)
                } else {
                    None
                }
            }
            13 => {
                if raw.eq_ignore_ascii_case("BasicSyncInfo") {
                    Some(Self::BasicSyncInfo)
                } else if raw.eq_ignore_ascii_case("DateLastSaved") {
                    Some(Self::DateLastSaved)
                } else {
                    None
                }
            }
            14 => {
                if raw.eq_ignore_ascii_case("OfficialRating") {
                    Some(Self::OfficialRating)
                } else if raw.eq_ignore_ascii_case("ProductionYear") {
                    Some(Self::ProductionYear)
                } else if raw.eq_ignore_ascii_case("RemoteTrailers") {
                    Some(Self::RemoteTrailers)
                } else {
                    None
                }
            }
            15 => {
                if raw.eq_ignore_ascii_case("CommunityRating") {
                    Some(Self::CommunityRating)
                } else if raw.eq_ignore_ascii_case("PrimaryImageTag") {
                    Some(Self::PrimaryImageTag)
                } else {
                    None
                }
            }
            16 => raw
                .eq_ignore_ascii_case("OriginalLanguage")
                .then_some(Self::OriginalLanguage),
            17 => raw
                .eq_ignore_ascii_case("BackdropImageTags")
                .then_some(Self::BackdropImageTags),
            18 => {
                if raw.eq_ignore_ascii_case("KnownForDepartment") {
                    Some(Self::KnownForDepartment)
                } else if raw.eq_ignore_ascii_case("PrimaryImageItemId") {
                    Some(Self::PrimaryImageItemId)
                } else if raw.eq_ignore_ascii_case("RecursiveItemCount") {
                    Some(Self::RecursiveItemCount)
                } else {
                    None
                }
            }
            19 => raw
                .eq_ignore_ascii_case("ProductionLocations")
                .then_some(Self::ProductionLocations),
            23 => raw
                .eq_ignore_ascii_case("PrimaryImageAspectRatio")
                .then_some(Self::PrimaryImageAspectRatio),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) struct EmbyFieldSet {
    bits: u64,
    explicit: bool,
}

impl EmbyFieldSet {
    const NFO_MASK: u64 = EmbyField::CommunityRating.bit()
        | EmbyField::PremiereDate.bit()
        | EmbyField::EndDate.bit()
        | EmbyField::RunTimeTicks.bit()
        | EmbyField::OriginalLanguage.bit()
        | EmbyField::Status.bit()
        | EmbyField::OfficialRating.bit()
        | EmbyField::ProviderIds.bit()
        | EmbyField::Taglines.bit()
        | EmbyField::Genres.bit()
        | EmbyField::GenreItems.bit()
        | EmbyField::Studios.bit()
        | EmbyField::RemoteTrailers.bit()
        | EmbyField::ExternalUrls.bit()
        | EmbyField::HomePageUrl.bit()
        | EmbyField::People.bit();

    pub(in super::super) fn parse(fields: Option<&str>) -> Self {
        let Some(fields) = fields else {
            return Self {
                bits: u64::MAX,
                explicit: false,
            };
        };
        let mut bits = 0_u64;
        for token in fields.split(',') {
            let trimmed = token.trim();
            if !trimmed.is_empty()
                && let Some(field) = EmbyField::from_name(trimmed)
            {
                bits |= field.bit();
            }
        }
        Self {
            bits,
            explicit: true,
        }
    }

    #[inline]
    pub(in super::super) const fn is_all(self) -> bool {
        !self.explicit
    }

    #[inline]
    pub(in super::super) const fn includes(self, field: EmbyField) -> bool {
        (self.bits & field.bit()) != 0
    }

    #[inline]
    pub(in super::super) const fn explicitly_includes(self, field: EmbyField) -> bool {
        self.explicit && self.includes(field)
    }

    #[inline]
    pub(in super::super) const fn nfo_fields_requested(self) -> bool {
        (self.bits & Self::NFO_MASK) != 0
    }
}

/// Filmly sends `ShareLevel` as a capability hint on item detail requests. It
/// is not a field selector, so discard it before applying the Emby field
/// projection; if it is the only value, keep the normal full-detail response.
pub(in super::super) fn emby_detail_fields(fields: Option<&str>) -> Option<String> {
    let fields = fields?;
    let filtered = fields
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty() && !field.eq_ignore_ascii_case("ShareLevel"))
        .collect::<Vec<_>>();
    (!filtered.is_empty()).then(|| filtered.join(","))
}

/// Emby item detail responses include the media-source summary even when a
/// client supplies a narrow Fields projection. Keep that detail behavior
/// separate from catalog list projections, which continue honoring Fields.
pub(in super::super) fn emby_item_detail_response_fields(fields: Option<&str>) -> Option<String> {
    let mut fields = emby_detail_fields(fields)?
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for required in [
        "MediaSources",
        "RunTimeTicks",
        "Container",
        "Size",
        "Bitrate",
    ] {
        if !fields
            .iter()
            .any(|field| field.eq_ignore_ascii_case(required))
        {
            fields.push(required.to_owned());
        }
    }
    Some(fields.join(","))
}

pub(in super::super) fn normalize_emby_item_type(value: &str) -> Option<String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "movie" => Some("MOVIE".to_owned()),
        "series" | "show" => Some("SERIES".to_owned()),
        "season" => Some("SEASON".to_owned()),
        "episode" => Some("EPISODE".to_owned()),
        "boxset" | "box_set" => Some("BOX_SET".to_owned()),
        "folder" => Some("FOLDER".to_owned()),
        "video" => Some("VIDEO".to_owned()),
        _ => None,
    }
}

/// Parses an Emby `IncludeItemTypes` value into normalized item types.
///
/// An absent or empty value means "every type". A non-empty value where nothing is recognized
/// becomes `__NO_MATCH__`, so the filter matches no rows instead of silently dropping the
/// restriction; a mixed value keeps only the recognized types. `/Items` and the filter-metadata
/// endpoints share this rule so they cannot disagree.
pub(in super::super) fn emby_item_types_from_value(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let raw_values = value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    let normalized = raw_values
        .iter()
        .filter_map(|value| normalize_emby_item_type(value))
        .collect::<Vec<_>>();
    if raw_values.is_empty() || !normalized.is_empty() {
        normalized
    } else {
        vec!["__NO_MATCH__".to_owned()]
    }
}

pub(in super::super) fn catalog_filter_from_values(
    item_types: Option<&str>,
    years: Option<&str>,
    is_played: Option<bool>,
    is_favorite: Option<bool>,
    sort_by: Option<&str>,
    sort_order: Option<&str>,
    metadata_pending: bool,
) -> CatalogFilter {
    let item_types = emby_item_types_from_value(item_types);
    let years = years
        .map(|values| {
            values
                .split(',')
                .filter_map(|value| value.trim().parse::<i64>().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    CatalogFilter {
        item_types,
        excluded_item_types: Vec::new(),
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years,
        genre_keys: Vec::new(),
        studio_keys: Vec::new(),
        tag_keys: Vec::new(),
        official_ratings: Vec::new(),
        person_ids: Vec::new(),
        person_names: Vec::new(),
        name_starts_with: None,
        name_starts_with_or_greater: None,
        name_less_than: None,
        is_played,
        is_favorite,
        is_resumable: false,
        min_date_last_saved: None,
        metadata_pending,
        sort_by: catalog_sort_from_value(sort_by),
        descending: sort_order.is_some_and(|value| value.eq_ignore_ascii_case("Descending")),
        include_total: true,
    }
}

fn catalog_sort_from_value(value: Option<&str>) -> CatalogSort {
    let field = value
        .unwrap_or("Name")
        .split(',')
        .map(str::trim)
        .find(|field| !field.is_empty())
        .unwrap_or("Name");
    match field.to_ascii_lowercase().as_str() {
        "sortname" => CatalogSort::SortName,
        "datecreated" => CatalogSort::DateCreated,
        "premieredate" => CatalogSort::PremiereDate,
        "productionyear" => CatalogSort::ProductionYear,
        "communityrating" | "rating" => CatalogSort::Rating,
        _ => CatalogSort::Name,
    }
}

/// Splits a `|`-separated Emby facet filter into lower-cased lookup keys (bounded, no blanks).
fn emby_facet_keys(value: Option<&str>) -> Vec<String> {
    let mut keys = Vec::new();
    for key in value
        .unwrap_or_default()
        .split('|')
        .map(|part| part.trim().to_lowercase())
        .filter(|part| !part.is_empty())
        .take(32)
    {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Splits a `|`- or `,`-separated Emby filter into distinct trimmed tokens up to `max_count`.
fn emby_delimited_tokens(value: Option<&str>, max_count: usize) -> Vec<String> {
    let mut tokens = Vec::new();
    for token in value
        .unwrap_or_default()
        .split(['|', ','])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .take(max_count)
    {
        let owned = token.to_owned();
        if !tokens.contains(&owned) {
            tokens.push(owned);
        }
    }
    tokens
}

fn merge_decoded_facet_ids(target: &mut Vec<String>, raw_ids: Option<&str>, kind: MediaFacetKind) {
    let raw_tokens = emby_delimited_tokens(raw_ids, 32);
    if raw_tokens.is_empty() {
        return;
    }
    let mut decoded_any = false;
    for token in raw_tokens {
        let decoded = decode_emby_facet_id(Some(kind), &token).or_else(|| {
            // `GET /Tags` exposes the plain tag name as `Id`, so accept plain names for `TagIds`.
            (kind == MediaFacetKind::Tag)
                .then(|| token.trim().to_lowercase())
                .filter(|value| !value.is_empty())
        });
        if let Some(key) = decoded {
            decoded_any = true;
            if target.len() < 32 && !target.contains(&key) {
                target.push(key);
            }
        }
    }
    if !decoded_any && target.is_empty() {
        target.push("__NO_MATCH__".to_owned());
    }
}

/// The Emby `Filters` values Lux understands.
#[derive(Default)]
struct EmbyItemFilters {
    is_played: Option<bool>,
    is_resumable: bool,
    is_favorite: bool,
}

/// Parses the comma-separated Emby `Filters` value case-insensitively.
///
/// Unknown values stay ignored. `IsUnplayed` keeps precedence over `IsPlayed`, as it did before
/// `IsResumable`/`IsFavorite` were understood.
fn emby_item_filters(value: Option<&str>) -> EmbyItemFilters {
    let mut parsed = EmbyItemFilters::default();
    let mut is_unplayed = false;
    let mut is_played = false;
    for value in value.unwrap_or_default().split(',').map(str::trim) {
        if value.eq_ignore_ascii_case("IsUnplayed") {
            is_unplayed = true;
        } else if value.eq_ignore_ascii_case("IsPlayed") {
            is_played = true;
        } else if value.eq_ignore_ascii_case("IsResumable") {
            parsed.is_resumable = true;
        } else if value.eq_ignore_ascii_case("IsFavorite") {
            parsed.is_favorite = true;
        }
    }
    if is_unplayed {
        parsed.is_played = Some(false);
    } else if is_played {
        parsed.is_played = Some(true);
    }
    parsed
}

pub(in super::super) fn catalog_filter_from_emby(query: &EmbyItemsQuery) -> CatalogFilter {
    let mut filter = catalog_filter_from_values(
        query.include_item_types.as_deref(),
        query.years.as_deref(),
        query.is_played,
        query.is_favorite,
        query.sort_by.as_deref(),
        query.sort_order.as_deref(),
        false,
    );
    filter.min_date_last_saved = query.min_date_last_saved;
    filter.genre_keys = emby_facet_keys(query.genres.as_deref());
    merge_decoded_facet_ids(
        &mut filter.genre_keys,
        query.genre_ids.as_deref(),
        MediaFacetKind::Genre,
    );
    filter.studio_keys = emby_facet_keys(query.studios.as_deref());
    merge_decoded_facet_ids(
        &mut filter.studio_keys,
        query.studio_ids.as_deref(),
        MediaFacetKind::Studio,
    );
    filter.tag_keys = emby_facet_keys(query.tags.as_deref());
    merge_decoded_facet_ids(
        &mut filter.tag_keys,
        query.tag_ids.as_deref(),
        MediaFacetKind::Tag,
    );
    filter.official_ratings = emby_facet_keys(query.official_ratings.as_deref())
        .into_iter()
        .map(|rating| rating.to_uppercase())
        .collect();
    filter.person_ids = emby_delimited_tokens(query.person_ids.as_deref(), 16)
        .into_iter()
        .map(|id| emby_internal_id(&id))
        .collect();
    filter.person_names = emby_delimited_tokens(query.person.as_deref(), 16)
        .into_iter()
        .map(|name| name.to_lowercase())
        .collect();
    filter.name_starts_with = query
        .name_starts_with
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    filter.name_starts_with_or_greater = query
        .name_starts_with_or_greater
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    filter.name_less_than = query
        .name_less_than
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let requested_filters = emby_item_filters(query.filters.as_deref());
    if requested_filters.is_played.is_some() {
        filter.is_played = requested_filters.is_played;
    }
    // `IsResumable` implies an unfinished item, and the storage predicate enforces
    // `is_played = 0` on its own. Combining it with `IsPlayed` is therefore a contradiction that
    // returns an empty page instead of letting one value silently win.
    filter.is_resumable = requested_filters.is_resumable;
    // The dedicated `IsFavorite` parameter stays authoritative; `Filters=IsFavorite` is the
    // standard-Emby spelling of `IsFavorite=true`.
    if filter.is_favorite.is_none() && requested_filters.is_favorite {
        filter.is_favorite = Some(true);
    }
    let ids = query.ids.as_deref().map(|values| {
        values
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    filter.item_ids = ids
        .as_ref()
        .map(|ids| ids.iter().map(|id| emby_internal_id(id)).collect());
    // MediaSourceId is a separate Emby identifier and is intentionally not
    // encoded as a numeric item id, so the candidates are resolved back to the
    // stored identifier before the `GET /Items?Ids=<MediaSourceId>` lookup.
    filter.media_source_ids = ids
        .as_ref()
        .map(|ids| ids.iter().map(|id| emby_internal_source_id(id)).collect());
    filter.provider_id_equals = query
        .any_provider_id_equals
        .as_deref()
        .map(parse_emby_provider_id_equals);
    filter.excluded_item_types = query
        .exclude_item_types
        .as_deref()
        .map(|values| {
            values
                .split(',')
                .filter_map(normalize_emby_item_type)
                .collect()
        })
        .unwrap_or_default();
    filter
}

fn parse_emby_provider_id_equals(value: &str) -> Vec<(String, String)> {
    value
        .split(',')
        .filter_map(|candidate| {
            let (provider, provider_id) = candidate.trim().split_once('.')?;
            let provider = provider.trim().to_ascii_lowercase();
            let provider_id = provider_id.trim();
            if provider.is_empty() || provider_id.is_empty() {
                return None;
            }
            Some((provider, provider_id.to_owned()))
        })
        .collect()
}

pub(in super::super) fn emby_compat_media_source_id<'a>(
    ids: Option<&'a str>,
    page: &CatalogPage,
) -> Option<&'a str> {
    ids?.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .find(|id| {
            let requested = emby_internal_source_id(id);
            page.items.iter().any(|item| {
                item.id != requested
                    && item
                        .media_sources
                        .iter()
                        .any(|source| source.id == requested)
            })
        })
}

pub(in super::super) fn emby_page_params(query: &EmbyItemsQuery) -> Result<(i64, i64), StatusCode> {
    let offset = query.start_index.unwrap_or(0);
    // `Limit=0` means "no explicit limit": count-only when totals were requested, otherwise the
    // endpoint default. Rejecting it would break clients that send the Emby default verbatim.
    let count_only = query.limit == Some(0) && query.enable_total_record_count == Some(true);
    let limit = if count_only {
        0
    } else {
        match query.limit {
            Some(value) if value > 0 => value,
            _ => 50,
        }
    };
    if offset < 0 || (!count_only && !(1..=EMBY_MAX_PAGE_LIMIT).contains(&limit)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

pub(super) fn emby_catalog_items_page_params(
    query: &EmbyItemsQuery,
) -> Result<(i64, i64), StatusCode> {
    // `Limit=0` is handled exactly once, by `emby_page_params`, so every item endpoint agrees:
    // it is a count-only request when totals are requested and a bad request otherwise.
    emby_page_params(query)
}

pub(in super::super) fn emby_show_episode_page_params(
    query: &EmbyItemsQuery,
) -> Result<(i64, i64), StatusCode> {
    let offset = query.start_index.unwrap_or(0);
    let limit = match query.limit {
        Some(value) if value > 0 => value,
        _ => EMBY_SHOW_EPISODE_DEFAULT_LIMIT,
    };
    if offset < 0 || !(1..=EMBY_MAX_PAGE_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

pub(in super::super) fn emby_person_page_params(
    query: &EmbyPersonsQuery,
) -> Result<(i64, i64), StatusCode> {
    let offset = query.start_index.unwrap_or(0);
    let limit = match query.limit {
        Some(value) if value > 0 => value,
        _ => 50,
    };
    if offset < 0 || !(1..=EMBY_MAX_PAGE_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

pub(in super::super) fn emby_person_sort(value: Option<&str>) -> Result<PersonSort, StatusCode> {
    match value
        .unwrap_or("Name")
        .split(',')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Name")
        .to_ascii_lowercase()
        .as_str()
    {
        "name" | "sortname" => Ok(PersonSort::Name),
        "datecreated" => Ok(PersonSort::DateCreated),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

pub(in super::super) fn emby_person_sort_order(value: Option<&str>) -> Result<bool, StatusCode> {
    match value
        .unwrap_or("Ascending")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "ascending" => Ok(false),
        "descending" => Ok(true),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

pub(in super::super) fn emby_person_type_filter(
    person_types: Option<&str>,
) -> Option<&'static str> {
    let mut requested = person_types
        .unwrap_or("Actor")
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty());
    requested
        .find(|value| value.eq_ignore_ascii_case("Actor"))
        .map(|_| "Actor")
}
