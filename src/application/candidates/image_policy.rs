use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum ImageLevel {
    Movie,
    Series,
    Season,
    Episode,
}

impl ImageLevel {
    pub(crate) const ALL: [Self; 4] = [Self::Movie, Self::Series, Self::Season, Self::Episode];

    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Movie => 0,
            Self::Series => 1,
            Self::Season => 2,
            Self::Episode => 3,
        }
    }

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Season => "season",
            Self::Episode => "episode",
        }
    }

    pub(super) fn from_key(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.key() == value)
    }

    pub(crate) fn from_item_type(item_type: &str) -> Option<Self> {
        match item_type {
            "MOVIE" => Some(Self::Movie),
            "SERIES" => Some(Self::Series),
            "SEASON" => Some(Self::Season),
            "EPISODE" => Some(Self::Episode),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ArtworkOverwrite {
    /// Follow the metadata refresh mode: fill-missing never replaces, full
    /// refresh replaces (the pre-existing behaviour).
    #[default]
    Inherit,
    /// Never touch an existing image of this type.
    Keep,
    /// Only download when the type is missing, even in a full refresh.
    Fill,
    /// Replace an existing image, but only in a full-refresh job.
    Overwrite,
}

impl ArtworkOverwrite {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value {
            "INHERIT" => Some(Self::Inherit),
            "KEEP" => Some(Self::Keep),
            "FILL" => Some(Self::Fill),
            "OVERWRITE" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

/// Which artwork origins may supply a type. Local files always win and are
/// never disabled per type, matching the metadata priority rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ArtworkSources {
    pub(crate) scraper: bool,
    pub(crate) screenshot: bool,
}

impl Default for ArtworkSources {
    fn default() -> Self {
        Self {
            scraper: true,
            screenshot: true,
        }
    }
}

impl ArtworkSources {
    pub(super) fn from_keys(values: &[String]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut sources = Self {
            scraper: false,
            screenshot: false,
        };
        for value in values {
            match value.as_str() {
                "SCRAPER" => sources.scraper = true,
                "SCREENSHOT" => sources.screenshot = true,
                _ => return None,
            }
        }
        Some(sources)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScraperRoles {
    pub(crate) primary: bool,
    pub(crate) backup: bool,
    pub(crate) supplement: bool,
}

impl Default for ScraperRoles {
    fn default() -> Self {
        Self {
            primary: true,
            backup: true,
            supplement: true,
        }
    }
}

impl ScraperRoles {
    /// Whether this cell accepts a library scraper with the given role. The
    /// library may also store `BOTH`, which serves as primary or backup.
    pub(crate) fn allows(self, role: &str) -> bool {
        match role {
            "PRIMARY" => self.primary,
            "BACKUP" => self.backup,
            "SUPPLEMENT" => self.supplement,
            "BOTH" => self.primary || self.backup,
            _ => true,
        }
    }

    pub(super) fn from_keys(values: &[String]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut roles = Self {
            primary: false,
            backup: false,
            supplement: false,
        };
        for value in values {
            match value.as_str() {
                "PRIMARY" => roles.primary = true,
                "BACKUP" => roles.backup = true,
                "SUPPLEMENT" => roles.supplement = true,
                _ => return None,
            }
        }
        Some(roles)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum EpisodeImagePolicy {
    /// Download the scraper still into FANART.
    #[default]
    ScraperStill,
    /// Keep the locally generated ffmpeg screenshot instead.
    LocalScreenshot,
    /// Neither: leave the episode without an image.
    None,
}

impl EpisodeImagePolicy {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value {
            "SCRAPER_STILL" => Some(Self::ScraperStill),
            "LOCAL_SCREENSHOT" => Some(Self::LocalScreenshot),
            "NONE" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct ArtworkPolicyOverride {
    pub(super) enabled: Option<bool>,
    pub(super) sources: Option<ArtworkSources>,
    pub(super) scraper_roles: Option<ScraperRoles>,
    pub(super) overwrite: Option<ArtworkOverwrite>,
    // A small numeric type keeps the copyable policy compact; the validated range is
    // 0..=20 for counts.
    pub(super) max_count: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct LevelOverrides {
    pub(super) thumbnail_scraping_mode: Option<ThumbnailScrapingMode>,
    pub(super) episode_image_policy: Option<EpisodeImagePolicy>,
    pub(super) artworks: [ArtworkPolicyOverride; IMAGE_TYPE_KEYS.len()],
}

/// Fully resolved policy for one (media level, image type) cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ImageTypePolicy {
    pub(crate) enabled: bool,
    pub(crate) sources: ArtworkSources,
    pub(crate) scraper_roles: ScraperRoles,
    pub(crate) overwrite: ArtworkOverwrite,
    pub(crate) max_count: usize,
}

pub(super) fn is_multi_image_type(image_type: &str) -> bool {
    matches!(image_type, "FANART" | "ART" | "WALLPAPER")
}

/// Inputs for one image writeback pass.
#[derive(Clone, Copy)]
pub(super) struct SelectedImageWrite<'a> {
    pub(super) item_type: &'a str,
    pub(super) source: &'a str,
    pub(super) mode: MetadataSelectionMode,
    pub(super) supplemental: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ImageSelectionPolicy {
    pub(super) poster: bool,
    pub(super) backdrop: bool,
    pub(super) artwork: bool,
    pub(super) banner: bool,
    pub(super) logo: bool,
    pub(super) thumbnail: bool,
    pub(super) disc: bool,
    pub(super) wallpaper: bool,
    pub(super) thumbnail_scraping_mode: ThumbnailScrapingMode,
    pub(super) max_backdrop_count: i64,
    pub(super) levels: [LevelOverrides; ImageLevel::ALL.len()],
    pub(crate) metadata_write_target: crate::application::metadata_writeback::MetadataWriteTarget,
}

impl ImageSelectionPolicy {
    pub(crate) fn from_json(library: Option<&str>, global: Option<&str>) -> Self {
        let mut policy = library
            .and_then(parse_image_selection_policy)
            .or_else(|| global.and_then(parse_image_selection_policy))
            .unwrap_or_else(default_image_selection_policy);
        policy.metadata_write_target =
            crate::application::metadata_writeback::resolve_metadata_write_target_from_json(
                library, global,
            );
        policy
    }

    pub(crate) fn from_json_cached<'a>(
        cache: &mut HashMap<(Option<&'a str>, Option<&'a str>), Self>,
        library: Option<&'a str>,
        global: Option<&'a str>,
    ) -> Self {
        let key = (library, global);
        if let Some(policy) = cache.get(&key) {
            return *policy;
        }
        let policy = Self::from_json(library, global);
        cache.insert(key, policy);
        policy
    }

    /// Legacy flat view: the pre-existing type switches, used by callers that
    /// do not know which media level they are handling yet.
    pub(super) fn enabled_types(self) -> impl Iterator<Item = &'static str> {
        self.flat_enabled_types()
    }

    pub(super) fn flat_enabled_types(self) -> impl Iterator<Item = &'static str> {
        IMAGE_TYPE_KEYS
            .into_iter()
            .filter(move |image_type| self.flat_type_enabled(image_type))
    }

    pub(super) fn flat_type_enabled(self, image_type: &str) -> bool {
        let screenshots_enabled =
            !matches!(self.thumbnail_scraping_mode, ThumbnailScrapingMode::None);
        match image_type {
            "POSTER" => self.poster && screenshots_enabled,
            "FANART" => self.backdrop,
            "ART" => self.artwork,
            "LOGO" => self.logo,
            "THUMB" => self.thumbnail && screenshots_enabled,
            "BANNER" => self.banner,
            "DISC" => self.disc,
            "WALLPAPER" => self.wallpaper,
            _ => false,
        }
    }

    /// Resolved scraping mode for one media level; a level may override the
    /// global thumbnail mode.
    pub(crate) fn thumbnail_scraping_mode_for(self, level: ImageLevel) -> ThumbnailScrapingMode {
        self.levels[level.index()]
            .thumbnail_scraping_mode
            .unwrap_or(self.thumbnail_scraping_mode)
    }

    /// Episode image semantics: scraper still, local screenshot, or nothing.
    pub(crate) fn episode_image_policy(self) -> EpisodeImagePolicy {
        let level = &self.levels[ImageLevel::Episode.index()];
        level.episode_image_policy.unwrap_or_else(|| {
            match self.thumbnail_scraping_mode_for(ImageLevel::Episode) {
                ThumbnailScrapingMode::ScraperFirst => EpisodeImagePolicy::ScraperStill,
                ThumbnailScrapingMode::ScreenshotFirst => EpisodeImagePolicy::LocalScreenshot,
                ThumbnailScrapingMode::None => EpisodeImagePolicy::None,
            }
        })
    }

    /// Cell derived only from the flat switches, used when a media level has no
    /// override for that image type.
    pub(super) fn flat_type_policy(self, image_type: &str) -> ImageTypePolicy {
        let max_count = if is_multi_image_type(image_type) {
            usize::try_from(self.max_backdrop_count.clamp(0, MAX_IMAGE_VARIANTS as i64))
                .unwrap_or_default()
        } else {
            1
        };
        ImageTypePolicy {
            enabled: self.flat_type_enabled(image_type),
            sources: ArtworkSources::default(),
            scraper_roles: ScraperRoles::default(),
            overwrite: ArtworkOverwrite::default(),
            max_count,
        }
    }

    /// Resolved cell for one (level, image type) pair.
    pub(crate) fn type_policy(
        self,
        level: ImageLevel,
        image_type: &str,
    ) -> Option<ImageTypePolicy> {
        let index = image_type_index(image_type)?;
        let level_overrides = &self.levels[level.index()];
        let overrides = &level_overrides.artworks[index];
        let flat = self.flat_type_policy(image_type);
        Some(ImageTypePolicy {
            enabled: self.resolved_type_enabled(level, image_type),
            sources: overrides.sources.unwrap_or(flat.sources),
            scraper_roles: overrides.scraper_roles.unwrap_or(flat.scraper_roles),
            overwrite: overrides.overwrite.unwrap_or(flat.overwrite),
            max_count: overrides
                .max_count
                .map(usize::from)
                .unwrap_or(flat.max_count),
        })
    }

    /// Resolved cell for an item type that may fall outside the artwork levels
    /// (VIDEO/HOMEVIDEOS and other unscraped types keep the flat switches).
    pub(crate) fn type_policy_for_item_type(
        self,
        item_type: &str,
        image_type: &str,
    ) -> ImageTypePolicy {
        match ImageLevel::from_item_type(item_type) {
            Some(level) => self
                .type_policy(level, image_type)
                .unwrap_or_else(|| self.flat_type_policy(image_type)),
            None => self.flat_type_policy(image_type),
        }
    }

    /// True when any image type of this item restricts which scraper roles may
    /// supply artwork, so the writer only pays for one role lookup when needed.
    pub(crate) fn has_scraper_role_restrictions(self, item_type: &str) -> bool {
        IMAGE_TYPE_KEYS.into_iter().any(|image_type| {
            self.type_policy_for_item_type(item_type, image_type)
                .scraper_roles
                != ScraperRoles::default()
        })
    }

    pub(crate) fn enabled_types_for_item_type(self, item_type: &str) -> Vec<&'static str> {
        match ImageLevel::from_item_type(item_type) {
            Some(level) => self.enabled_types_for(level).collect(),
            None => self.enabled_types().collect(),
        }
    }

    pub(crate) fn thumbnail_scraping_mode_for_item_type(
        self,
        item_type: &str,
    ) -> ThumbnailScrapingMode {
        match ImageLevel::from_item_type(item_type) {
            Some(level) => self.thumbnail_scraping_mode_for(level),
            None => self.thumbnail_scraping_mode,
        }
    }

    /// Resolved enabled image types for one media level.
    pub(crate) fn enabled_types_for(self, level: ImageLevel) -> impl Iterator<Item = &'static str> {
        IMAGE_TYPE_KEYS
            .into_iter()
            .filter(move |image_type| self.resolved_type_enabled(level, image_type))
    }

    pub(super) fn resolved_type_enabled(self, level: ImageLevel, image_type: &str) -> bool {
        let overrides = self.levels[level.index()];
        let enabled = overrides.artworks[image_type_index(image_type).unwrap_or(0)]
            .enabled
            .unwrap_or_else(|| self.flat_type_enabled(image_type));
        if matches!(image_type, "POSTER" | "THUMB")
            && matches!(
                self.thumbnail_scraping_mode_for(level),
                ThumbnailScrapingMode::None
            )
        {
            return false;
        }
        enabled
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredImageStrategy {
    #[serde(default = "default_true")]
    pub(super) poster: bool,
    #[serde(default = "default_true")]
    pub(super) backdrop: bool,
    #[serde(default)]
    pub(super) artwork: bool,
    #[serde(default)]
    pub(super) banner: bool,
    #[serde(default = "default_true")]
    pub(super) logo: bool,
    #[serde(default = "default_true")]
    pub(super) thumbnail: bool,
    #[serde(default)]
    pub(super) disc: bool,
    #[serde(default)]
    pub(super) wallpaper: bool,
    #[serde(default)]
    pub(super) thumbnail_scraping_mode: Option<String>,
    #[serde(default)]
    pub(super) max_backdrop_count: Option<i64>,
    #[serde(default)]
    pub(super) levels: BTreeMap<String, StoredImageLevel>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredImageLevel {
    #[serde(default)]
    pub(super) thumbnail_scraping_mode: Option<String>,
    #[serde(default)]
    pub(super) episode_image_policy: Option<String>,
    #[serde(default)]
    pub(super) artworks: BTreeMap<String, StoredArtworkPolicy>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredArtworkPolicy {
    #[serde(default)]
    pub(super) enabled: Option<bool>,
    #[serde(default)]
    pub(super) sources: Option<Vec<String>>,
    #[serde(default)]
    pub(super) scraper_roles: Option<Vec<String>>,
    #[serde(default)]
    pub(super) overwrite: Option<String>,
    #[serde(default)]
    pub(super) max_count: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredMediaStrategy {
    #[serde(default)]
    pub(super) images: StoredImageStrategy,
}

pub(super) fn default_true() -> bool {
    true
}

/// Built-in cap for multi-image artwork; matches `MAX_IMAGE_VARIANTS` so the
/// legacy "append several backdrops" behaviour stays the default.
pub(super) const DEFAULT_BACKDROP_MAX_COUNT: i64 = MAX_IMAGE_VARIANTS as i64;

pub(super) fn default_image_selection_policy() -> ImageSelectionPolicy {
    ImageSelectionPolicy {
        poster: true,
        backdrop: true,
        logo: true,
        thumbnail: true,
        thumbnail_scraping_mode: ThumbnailScrapingMode::ScraperFirst,
        max_backdrop_count: DEFAULT_BACKDROP_MAX_COUNT,
        ..ImageSelectionPolicy::default()
    }
}

pub(super) fn parse_image_selection_policy(value: &str) -> Option<ImageSelectionPolicy> {
    let strategy = parse_stored_image_strategy(value)?;
    Some(policy_from_stored_strategy(strategy))
}

pub(super) fn parse_stored_image_strategy(value: &str) -> Option<StoredImageStrategy> {
    serde_json::from_str::<StoredMediaStrategy>(value)
        .ok()
        .map(|strategy| strategy.images)
}

pub(super) fn policy_from_stored_strategy(strategy: StoredImageStrategy) -> ImageSelectionPolicy {
    let thumbnail_scraping_mode =
        ThumbnailScrapingMode::parse(strategy.thumbnail_scraping_mode.as_deref());
    let mut levels = [LevelOverrides::default(); ImageLevel::ALL.len()];
    for (level_key, stored) in &strategy.levels {
        let Some(level) = ImageLevel::from_key(level_key) else {
            continue;
        };
        let mut overrides = LevelOverrides {
            thumbnail_scraping_mode: stored
                .thumbnail_scraping_mode
                .as_deref()
                .filter(|value| matches!(*value, "NONE" | "SCREENSHOT_FIRST" | "SCRAPER_FIRST"))
                .map(|value| ThumbnailScrapingMode::parse(Some(value))),
            episode_image_policy: stored
                .episode_image_policy
                .as_deref()
                .and_then(EpisodeImagePolicy::parse),
            ..LevelOverrides::default()
        };
        for (type_key, policy) in &stored.artworks {
            let Some(index) = image_type_index_from_settings_key(type_key) else {
                continue;
            };
            overrides.artworks[index] = ArtworkPolicyOverride {
                enabled: policy.enabled,
                sources: policy
                    .sources
                    .as_deref()
                    .and_then(ArtworkSources::from_keys),
                scraper_roles: policy
                    .scraper_roles
                    .as_deref()
                    .and_then(ScraperRoles::from_keys),
                overwrite: policy
                    .overwrite
                    .as_deref()
                    .and_then(ArtworkOverwrite::parse),
                max_count: policy
                    .max_count
                    .and_then(|count| u8::try_from(count.clamp(0, MAX_IMAGE_VARIANTS as i64)).ok()),
            };
        }
        levels[level.index()] = overrides;
    }
    ImageSelectionPolicy {
        poster: strategy.poster,
        backdrop: strategy.backdrop,
        artwork: strategy.artwork,
        banner: strategy.banner,
        logo: strategy.logo,
        thumbnail: strategy.thumbnail,
        disc: strategy.disc,
        wallpaper: strategy.wallpaper,
        thumbnail_scraping_mode,
        max_backdrop_count: strategy
            .max_backdrop_count
            .unwrap_or(DEFAULT_BACKDROP_MAX_COUNT),
        levels,
        metadata_write_target:
            crate::application::metadata_writeback::MetadataWriteTarget::MediaDir,
    }
}

pub(super) fn candidate_payload(
    candidate: &StoredMetadataCandidate,
) -> Result<CandidatePayload, MetadataSelectionError> {
    if candidate.provider.trim().is_empty() || candidate.provider_id.trim().is_empty() {
        return Err(MetadataSelectionError::InvalidCandidate(
            "provider and provider ID are required".to_owned(),
        ));
    }
    let value: Value = serde_json::from_str(&candidate.candidate_json)
        .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))?;
    let metadata = NfoMetadata {
        title: candidate_text(&value, &["title"]),
        original_title: candidate_text(&value, &["originalTitle", "original_title"]),
        overview: candidate_text(&value, &["overview", "plot"]),
        production_year: candidate_year(&value)?,
    };
    let tagline = candidate_text(&value, &["tagline", "Tagline"]);
    let website = candidate_text(&value, &["website", "Website", "homepage", "Homepage"]);
    let premiere_date = candidate_text(&value, &["premiereDate", "releaseDate", "release_date"]);
    let end_date = candidate_text(
        &value,
        &["endDate", "end_date", "lastAirDate", "last_air_date"],
    );
    let status = candidate_text(&value, &["status", "Status"]);
    let set_name = candidate_text(&value, &["setName", "set_name", "SetName"]);
    let set_id = candidate_text(&value, &["setId", "set_id", "SetId"]);
    let collection_name = candidate_text(&value, &["collectionName", "collection_name"]);
    let collection_provider_id =
        candidate_text(&value, &["collectionProviderId", "collection_provider_id"]);
    let original_language = candidate_text(&value, &["originalLanguage", "original_language"]);
    let rating = candidate_rating(&value)?;
    let votes = candidate_integer(&value, &["votes", "Votes", "voteCount", "vote_count"])?;
    let runtime = candidate_integer(&value, &["runtime", "Runtime"])?
        .and_then(|value| i32::try_from(value).ok());
    let certification = candidate_text(
        &value,
        &[
            "certification",
            "Certification",
            "officialRating",
            "OfficialRating",
            "mpaa",
        ],
    );
    let countries = candidate_string_array(&value, &["countries", "Countries", "country"]);
    let genres = candidate_string_array(&value, &["genres", "Genres", "genre"]);
    let studios = candidate_string_array(&value, &["studios", "Studios", "studio"]);
    let provider_ids = candidate_provider_ids(&value)?;
    let directors = candidate_credits(&value, "directors")?;
    let writers = candidate_credits(&value, "writers")?;
    let trailers: Vec<String> =
        candidate_string_array(&value, &["trailers", "Trailers", "trailer"])
            .into_iter()
            .filter(|url| is_http_url(url))
            .collect();
    let (images, typed_images_present) = candidate_images(&value);
    let image_crops = candidate_image_crops_from_json(&value);
    let poster_url = candidate_url(&value, &["posterUrl", "poster_url", "poster"]);
    let fanart_url = candidate_url(
        &value,
        &[
            "fanartUrl",
            "fanart_url",
            "backdropUrl",
            "backdrop_url",
            "backdrop",
        ],
    );
    let actors = candidate_actors(&value)?;
    if metadata.title.is_none()
        && metadata.original_title.is_none()
        && metadata.overview.is_none()
        && metadata.production_year.is_none()
        && rating.is_none()
        && tagline.is_none()
        && website.is_none()
        && premiere_date.is_none()
        && end_date.is_none()
        && status.is_none()
        && set_name.is_none()
        && set_id.is_none()
        && original_language.is_none()
        && votes.is_none()
        && runtime.is_none()
        && certification.is_none()
        && images.values().all(Vec::is_empty)
        && poster_url.is_none()
        && fanart_url.is_none()
        && actors.is_empty()
        && directors.is_empty()
        && writers.is_empty()
        && countries.is_empty()
        && genres.is_empty()
        && studios.is_empty()
        && provider_ids.is_empty()
        && trailers.is_empty()
    {
        return Err(MetadataSelectionError::InvalidCandidate(
            "candidate contains no writable metadata or images".to_owned(),
        ));
    }
    let movie_nfo = MovieNfoMetadata {
        base: metadata.clone(),
        rating,
        votes,
        tagline,
        premiered: premiere_date.clone(),
        releasedate: premiere_date.clone(),
        last_air_date: end_date.clone(),
        runtime,
        status: status.clone(),
        original_language: original_language.clone(),
        website,
        set_name,
        set_id,
        poster_url: poster_url.clone(),
        fanart_url: fanart_url.clone(),
        certification,
        countries,
        genres,
        studios,
        provider_ids,
        directors,
        writers,
        actors: actors.clone(),
        trailers,
    };
    Ok(CandidatePayload {
        metadata,
        movie_nfo,
        collection_name,
        collection_provider_id,
        premiere_date,
        end_date,
        status,
        original_language,
        rating,
        images,
        image_crops,
        typed_images_present,
        poster_url,
        fanart_url,
        actors,
    })
}

fn candidate_image_crops_from_json(
    value: &Value,
) -> BTreeMap<String, crate::application::scraper::ScraperImageCrop> {
    let Some(map) = value
        .get("imageCrops")
        .or_else(|| value.get("image_crops"))
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
    let mut crops = BTreeMap::new();
    for (key, raw_crop) in map {
        if let Ok(crop) = serde_json::from_value::<crate::application::scraper::ScraperImageCrop>(
            raw_crop.clone(),
        ) && crop.is_valid()
        {
            crops.insert(key.clone(), crop);
        }
    }
    crops
}

pub(super) fn candidate_integer(
    value: &Value,
    fields: &[&str],
) -> Result<Option<i64>, MetadataSelectionError> {
    let Some(raw) = fields.iter().find_map(|field| value.get(*field)) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    raw.as_i64().map(Some).ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("integer metadata field is invalid".to_owned())
    })
}

pub(super) fn candidate_string_array(value: &Value, fields: &[&str]) -> Vec<String> {
    fields
        .iter()
        .find_map(|field| value.get(*field))
        .map(candidate_values)
        .unwrap_or_default()
}

pub(super) fn candidate_provider_ids(
    value: &Value,
) -> Result<BTreeMap<String, String>, MetadataSelectionError> {
    let Some(raw) = value
        .get("providerIds")
        .or_else(|| value.get("provider_ids"))
    else {
        return Ok(BTreeMap::new());
    };
    let object = raw.as_object().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("providerIds must be an object".to_owned())
    })?;
    let parsed = object
        .iter()
        .filter_map(|(provider, value)| {
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| (provider.to_owned(), value.to_owned()))
        })
        .collect::<BTreeMap<String, String>>();
    Ok(crate::application::metadata::normalize_provider_ids(
        &parsed,
    ))
}

pub(super) fn candidate_credits(
    value: &Value,
    field: &str,
) -> Result<Vec<MovieNfoCredit>, MetadataSelectionError> {
    let Some(raw) = value.get(field) else {
        return Ok(Vec::new());
    };
    let credits = raw.as_array().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate(format!("{field} must be an array"))
    })?;
    Ok(credits
        .iter()
        .filter_map(|credit| {
            let object = credit.as_object()?;
            let id = object
                .get("providerId")
                .or_else(|| object.get("provider_id"))
                .or_else(|| object.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)?;
            let name = object.get("name").and_then(Value::as_str)?.trim();
            (valid_person_id(id) && !name.is_empty()).then(|| MovieNfoCredit {
                provider_id: id.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect())
}

pub(super) fn is_http_url(value: &str) -> bool {
    let value = value.trim();
    (value.starts_with("https://") || value.starts_with("http://")) && value.len() <= 2048
}

pub(super) fn candidate_rating(value: &Value) -> Result<Option<f64>, MetadataSelectionError> {
    let Some(raw) = ["rating", "Rating", "voteAverage", "vote_average"]
        .iter()
        .find_map(|field| value.get(*field))
    else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let rating = raw.as_f64().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("rating must be a number".to_owned())
    })?;
    if !rating.is_finite() || !(0.0..=10.0).contains(&rating) {
        return Err(MetadataSelectionError::InvalidCandidate(
            "rating must be between 0 and 10".to_owned(),
        ));
    }
    Ok(Some(rating))
}

#[derive(Deserialize)]
pub(super) struct CandidateActorCredits {
    #[serde(default)]
    pub(super) actors: Vec<ActorCredit>,
}

pub(super) fn candidate_actor_credits(
    candidate_json: &str,
) -> Result<Vec<ActorCredit>, MetadataSelectionError> {
    let candidate = serde_json::from_str::<CandidateActorCredits>(candidate_json)
        .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))?;
    validate_candidate_actors(candidate.actors)
}

pub(super) fn candidate_actors(value: &Value) -> Result<Vec<ActorCredit>, MetadataSelectionError> {
    let Some(raw) = value.get("actors") else {
        return Ok(Vec::new());
    };
    let actors = raw.as_array().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("actors must be an array".to_owned())
    })?;
    let actors = actors
        .iter()
        .take(MAX_MOVIE_NFO_ACTORS)
        .map(|actor| {
            serde_json::from_value::<ActorCredit>(actor.clone()).map_err(|error| {
                MetadataSelectionError::InvalidCandidate(format!("actor is invalid: {error}"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    validate_candidate_actors(actors)
}

pub(super) fn validate_candidate_actors(
    actors: Vec<ActorCredit>,
) -> Result<Vec<ActorCredit>, MetadataSelectionError> {
    actors
        .into_iter()
        .take(MAX_MOVIE_NFO_ACTORS)
        .map(|actor| {
            let id = actor.id.trim();
            let name = actor.name.trim();
            if (!id.is_empty() && !valid_person_id(id)) || name.is_empty() {
                return Err(MetadataSelectionError::InvalidCandidate(
                    "actor provider ID and name are required".to_owned(),
                ));
            }
            Ok(ActorCredit {
                id: id.to_owned(),
                provider: actor.provider,
                name: name.to_owned(),
                ..actor
            })
        })
        .collect()
}

pub(super) fn candidate_images(value: &Value) -> (BTreeMap<String, Vec<String>>, bool) {
    let Some(object) = value.get("images").and_then(Value::as_object) else {
        return (BTreeMap::new(), false);
    };
    let mut images = BTreeMap::new();
    for (key, raw) in object {
        let Some(image_type) = candidate_image_type(key) else {
            continue;
        };
        let urls = candidate_values(raw);
        if !urls.is_empty() {
            images.insert(image_type.to_owned(), urls);
        }
    }
    (images, true)
}

pub(super) fn candidate_image_type(value: &str) -> Option<&'static str> {
    match value.to_ascii_uppercase().as_str() {
        "POSTER" => Some("POSTER"),
        "FANART" => Some("FANART"),
        "LOGO" => Some("LOGO"),
        "THUMB" | "THUMBNAIL" => Some("THUMB"),
        "BANNER" => Some("BANNER"),
        "DISC" | "DISCART" => Some("DISC"),
        "ART" | "ARTWORK" => Some("ART"),
        "WALLPAPER" => Some("WALLPAPER"),
        _ => None,
    }
}

pub(super) fn candidate_values(value: &Value) -> Vec<String> {
    match value {
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::String(value) if !value.trim().is_empty() => vec![value.trim().to_owned()],
        _ => Vec::new(),
    }
}

pub(super) fn candidate_text(value: &Value, fields: &[&str]) -> Option<String> {
    fields.iter().find_map(|field| {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

pub(super) fn candidate_year(value: &Value) -> Result<Option<i32>, MetadataSelectionError> {
    let raw = value
        .get("productionYear")
        .or_else(|| value.get("production_year"))
        .or_else(|| value.get("release_date"));
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let year = if let Some(year) = raw.as_i64() {
        i32::try_from(year).ok()
    } else {
        raw.as_str()
            .and_then(|value| value.get(..4))
            .and_then(|value| value.parse::<i32>().ok())
    };
    match year {
        Some(year) if (1800..=2200).contains(&year) => Ok(Some(year)),
        _ => Err(MetadataSelectionError::InvalidCandidate(
            "production year is invalid".to_owned(),
        )),
    }
}

pub(super) fn candidate_url(value: &Value, fields: &[&str]) -> Option<String> {
    fields
        .iter()
        .find_map(|field| value.get(*field).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| is_http_url(value))
        .map(str::to_owned)
}

pub(super) fn candidate_view(
    row: StoredMetadataCandidate,
    current: Option<&StoredMediaMetadata>,
) -> Result<MetadataCandidateView, MetadataCandidateError> {
    let candidate: Value = serde_json::from_str(&row.candidate_json)
        .map_err(|error| MetadataCandidateError::InvalidCandidateJson(error.to_string()))?;
    Ok(candidate_view_with_value(row, current, candidate))
}

pub(super) fn candidate_view_with_value(
    row: StoredMetadataCandidate,
    current: Option<&StoredMediaMetadata>,
    mut candidate: Value,
) -> MetadataCandidateView {
    if let Some(candidate) = candidate.as_object_mut() {
        candidate.remove("metadataDetailsVersion");
    }
    let field_diffs = current
        .map(|current| field_diffs(current, &candidate))
        .unwrap_or_default();
    MetadataCandidateView {
        id: row.id,
        item_id: row.item_id,
        item_title: row.item_title,
        provider: row.provider,
        provider_id: row.provider_id,
        candidate,
        score: row.score,
        status: row.status,
        expires_at: row.expires_at,
        field_diffs,
    }
}

pub(super) fn field_diffs(
    current: &StoredMediaMetadata,
    candidate: &Value,
) -> Vec<MetadataFieldDiff> {
    let provenance =
        serde_json::from_str::<Value>(current.provenance_json.as_deref().unwrap_or("{}"))
            .unwrap_or_else(|_| json!({}));
    let fields = [
        (
            "title",
            Value::String(current.title.clone()),
            candidate_value(candidate, "title"),
        ),
        (
            "originalTitle",
            optional_string_value(current.original_title.as_deref()),
            candidate_value_alias(candidate, &["originalTitle", "original_title"]),
        ),
        (
            "overview",
            optional_string_value(current.overview.as_deref()),
            candidate_value(candidate, "overview"),
        ),
        (
            "productionYear",
            current
                .production_year
                .map(Value::from)
                .unwrap_or(Value::Null),
            candidate_production_year(candidate),
        ),
    ];
    fields
        .into_iter()
        .filter_map(|(field, current, candidate)| {
            let candidate = candidate?;
            (current != candidate).then(|| MetadataFieldDiff {
                field: field.to_owned(),
                current,
                candidate,
                provenance: provenance
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

pub(super) fn optional_string_value(value: Option<&str>) -> Value {
    value.map(Value::from).unwrap_or(Value::Null)
}

pub(super) fn candidate_value(candidate: &Value, field: &str) -> Option<Value> {
    candidate.get(field).and_then(|value| {
        (!value.is_null()).then(|| {
            value
                .as_str()
                .map(|value| Value::String(value.trim().to_owned()))
                .unwrap_or_else(|| value.clone())
        })
    })
}

pub(super) fn candidate_value_alias(candidate: &Value, fields: &[&str]) -> Option<Value> {
    fields
        .iter()
        .find_map(|field| candidate_value(candidate, field))
}

pub(super) fn candidate_production_year(candidate: &Value) -> Option<Value> {
    if let Some(value) = candidate_value_alias(candidate, &["productionYear", "production_year"]) {
        return Some(value);
    }
    candidate
        .get("release_date")
        .and_then(Value::as_str)
        .and_then(|value| value.get(..4))
        .and_then(|value| value.parse::<i64>().ok())
        .map(Value::from)
}
