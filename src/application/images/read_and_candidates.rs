use super::*;

#[derive(Clone)]
pub struct ImageCandidateService {
    database: Database,
    scraper: ScraperProvider,
    resolver: Option<ScraperResolver>,
}

/// One interactive image search.
///
/// `images` holds the candidates that passed every filter. The diagnostics describe what the
/// scraper returned before the language filter, so an empty result can say why it is empty instead
/// of looking like a broken search.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageSearchOutcome {
    pub images: Vec<ImageCandidate>,
    /// Language codes of the scraper images of the requested type, before the language filter.
    pub available_languages: Vec<String>,
    /// How many typed scraper images the language filter removed.
    pub filtered_by_language: usize,
    /// Normalized image types the scraper returned for this item (`POSTER`, `LOGO`, `BACKDROP`).
    ///
    /// A source that only returns posters (the Douban plugin does) makes `LOGO` searches empty;
    /// this list lets the administrator see that instead of guessing.
    pub available_image_types: Vec<String>,
    /// Display name of the scraper that answered, when the host knows it.
    pub source: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageCandidate {
    pub id: String,
    pub image_type: String,
    pub image_index: i64,
    pub language: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub source: String,
    pub url: String,
}

impl ImageCandidateService {
    pub fn new<T>(database: Database, scraper: T) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self {
            database,
            scraper: scraper.into(),
            resolver: None,
        }
    }

    pub fn with_resolver<T>(database: Database, scraper: T, resolver: ScraperResolver) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self {
            database,
            scraper: scraper.into(),
            resolver: Some(resolver),
        }
    }

    pub async fn search(
        &self,
        item_id: &str,
        image_type: &str,
        language: Option<&str>,
        source: Option<&str>,
    ) -> Result<ImageSearchOutcome, ImageCandidateError> {
        let image_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageCandidateError::InvalidImageType(image_type.to_owned()))?;
        let source = source.map(str::trim).filter(|value| !value.is_empty());
        if source.is_some_and(|value| value.chars().count() > 64) {
            return Err(ImageCandidateError::InvalidSource);
        }
        let language = language.unwrap_or_default().trim();
        if language.len() > 32 {
            return Err(ImageCandidateError::InvalidLanguage);
        }
        let identity = self
            .database
            .find_media_item_image_identity(item_id)
            .await?
            .ok_or(ImageCandidateError::ItemNotFound)?;
        let provider_id = identity
            .provider_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or(ImageCandidateError::ItemNotIdentified)?;
        let item_type = match identity.item_type.as_str() {
            "MOVIE" => ScraperItemType::Movie,
            "SERIES" => ScraperItemType::Series,
            "SEASON" => ScraperItemType::Season,
            "EPISODE" => ScraperItemType::Episode,
            _ => return Err(ImageCandidateError::ItemNotScrapable),
        };
        let (scraper, source_name) = self
            .provider_for_item(item_id, identity.provider_name.as_deref())
            .await?;
        let mut image_request = ScraperImageRequest::new(item_type, provider_id, language);
        image_request.original_language = identity.original_language.clone();
        image_request.season_number = identity
            .season_number
            .map(|value| i32::try_from(value).map_err(|_| ImageCandidateError::InvalidItem))
            .transpose()?;
        image_request.episode_number = identity
            .episode_number
            .map(|value| i32::try_from(value).map_err(|_| ImageCandidateError::InvalidItem))
            .transpose()?;
        let image_response = scraper
            .images_generic(image_request)
            .await
            .map_err(ImageCandidateError::Scraper)?;
        let original_language_mode = image_response.original_language_mode;
        let available_image_types = available_image_types(&image_response.images);
        let images = image_response.images;
        let requested_language = language.split('-').next().filter(|value| !value.is_empty());
        let typed_images = images
            .into_iter()
            .filter(|image| matches_image_type(image, image_type))
            .filter(|image| {
                source.is_none_or(|source| {
                    image
                        .provider_name
                        .as_deref()
                        .is_some_and(|value| value.eq_ignore_ascii_case(source))
                })
            })
            .collect::<Vec<_>>();
        let available_languages = available_image_languages(&typed_images);
        let original_language_for_filter = original_language_mode
            .then_some(identity.original_language.as_deref())
            .flatten();
        let mut filtered_by_language = 0;
        let images = typed_images
            .into_iter()
            .enumerate()
            .filter(|(_, image)| {
                let matches = image_language_matches(
                    image.language.as_deref(),
                    requested_language,
                    original_language_for_filter,
                );
                if !matches {
                    filtered_by_language += 1;
                }
                matches
            })
            .map(|(index, image)| {
                let provider_name = image
                    .provider_name
                    .clone()
                    .or_else(|| identity.provider_name.clone())
                    .unwrap_or_else(|| "SCRAPER".to_owned());
                ImageCandidate {
                    id: format!(
                        "{}-{image_type}-{index}",
                        provider_name.to_ascii_lowercase()
                    ),
                    image_type: image_type.to_owned(),
                    image_index: i64::try_from(index).unwrap_or_default(),
                    language: image.language,
                    width: image.width,
                    height: image.height,
                    source: provider_name,
                    url: image.url,
                }
            })
            .take(50)
            .collect();
        Ok(ImageSearchOutcome {
            images,
            available_languages,
            filtered_by_language,
            available_image_types,
            source: source_name,
        })
    }

    /// The scraper that owns the item's stored provider id, with its display name.
    ///
    /// The provider id lives in one namespace (`Tmdb`, `Douban`, ...). Sending it to the library's
    /// first scraper only works when that scraper produced it; otherwise the request either fails
    /// or asks the wrong provider for images. Fall back to the first configured scraper (and the
    /// host's default) when nothing matches.
    async fn provider_for_item(
        &self,
        item_id: &str,
        provider_name: Option<&str>,
    ) -> Result<(ScraperProvider, Option<String>), ImageCandidateError> {
        let Some(resolver) = &self.resolver else {
            return Ok((self.scraper.clone(), provider_label(&self.scraper)));
        };
        let scrapers = resolver
            .for_item_ordered(item_id)
            .await
            .map_err(ImageCandidateError::Scraper)?;
        let provider_keys = scrapers
            .iter()
            .map(|scraper| scraper.provider.provider_key())
            .collect::<Vec<_>>();
        let Some(index) = pick_scraper_index(&provider_keys, provider_name) else {
            return Ok((self.scraper.clone(), provider_label(&self.scraper)));
        };
        let selected = &scrapers[index];
        let label = resolver
            .scraper_display_name(&selected.scraper_id)
            .await
            .or_else(|| provider_label(&selected.provider));
        Ok((selected.provider.clone(), label))
    }
}

/// The language codes the scraper returned for one image type, sorted and bounded.
///
/// Only codes reach a response body: they are short upstream values, never URLs or free text.
pub(super) fn available_image_languages(images: &[ScraperImage]) -> Vec<String> {
    let mut languages = images
        .iter()
        .filter_map(|image| image.language.as_deref())
        .map(str::trim)
        .filter(|language| !language.is_empty() && language.len() <= 32)
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
    languages.sort();
    languages.dedup();
    languages.truncate(8);
    languages
}

/// Normalized image types present in one scraper response, independent of the requested type.
pub(super) fn available_image_types(images: &[ScraperImage]) -> Vec<String> {
    let mut types = images
        .iter()
        .filter_map(|image| match image.image_type.as_str() {
            "Primary" | "Poster" | "POSTER" => Some("POSTER".to_owned()),
            "Logo" | "LOGO" => Some("LOGO".to_owned()),
            "Backdrop" | "Fanart" | "FANART" => Some("BACKDROP".to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    types.sort_unstable();
    types.dedup();
    types
}

/// The index of the configured scraper whose provider key owns the stored provider id namespace.
///
/// The stored provider ids live in one namespace (`Tmdb`, `Douban`, ...). Matching that namespace
/// keeps a Douban id from being sent to TMDb (or the reverse); when nothing matches, the first
/// configured scraper stays the default.
pub(super) fn pick_scraper_index(
    provider_keys: &[&str],
    provider_name: Option<&str>,
) -> Option<usize> {
    if let Some(name) = provider_name.map(str::trim).filter(|name| !name.is_empty())
        && let Some(index) = provider_keys.iter().position(|key| {
            let key = key.trim();
            !key.is_empty() && key.eq_ignore_ascii_case(name)
        })
    {
        return Some(index);
    }
    (!provider_keys.is_empty()).then_some(0)
}

/// The display name for a scraper provider when the plugin catalog is not involved.
pub(super) fn provider_label(provider: &ScraperProvider) -> Option<String> {
    let key = provider.provider_key().trim();
    (!key.is_empty()).then(|| key.to_owned())
}

pub(super) fn image_language_matches(
    image_language: Option<&str>,
    requested_language: Option<&str>,
    original_language: Option<&str>,
) -> bool {
    let Some(requested_language) = requested_language else {
        return true;
    };
    if image_language.is_some_and(|value| value == requested_language) {
        return true;
    }
    let Some(original_language) = original_language else {
        return false;
    };
    image_language.is_none()
        || image_language.is_some_and(|value| {
            value.eq_ignore_ascii_case(original_language) || value.eq_ignore_ascii_case("en")
        })
}

pub(super) fn matches_image_type(image: &ScraperImage, image_type: &str) -> bool {
    match image_type {
        "POSTER" | "DISC" => matches!(image.image_type.as_str(), "Primary" | "Poster" | "POSTER"),
        "LOGO" => matches!(image.image_type.as_str(), "Logo" | "LOGO"),
        "FANART" | "THUMB" | "BANNER" | "ART" | "WALLPAPER" => {
            matches!(image.image_type.as_str(), "Backdrop" | "Fanart" | "FANART")
        }
        _ => false,
    }
}

#[derive(Debug)]
pub enum ImageCandidateError {
    ItemNotFound,
    ItemNotIdentified,
    /// The item type has no online image source (home videos, folders and unresolved items).
    ItemNotScrapable,
    InvalidItem,
    InvalidImageType(String),
    InvalidLanguage,
    InvalidSource,
    Scraper(ScraperError),
    Storage(StorageError),
}

impl fmt::Display for ImageCandidateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemNotFound => formatter.write_str("media item not found"),
            Self::ItemNotIdentified => formatter.write_str("media item has no provider identity"),
            Self::ItemNotScrapable => {
                formatter.write_str("media item type has no online image source")
            }
            Self::InvalidItem => formatter.write_str("media item image identity is invalid"),
            Self::InvalidImageType(_) => formatter.write_str("unsupported image type"),
            Self::InvalidLanguage => formatter.write_str("image language is invalid"),
            Self::InvalidSource => formatter.write_str("unsupported image source"),
            Self::Scraper(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ImageCandidateError {}

impl From<StorageError> for ImageCandidateError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageWriteReport {
    pub id: String,
    pub image_type: String,
    pub path: PathBuf,
    pub content_type: &'static str,
    pub file_size: i64,
    pub content_tag: String,
}

pub(super) type ImageFormat = crate::domain::image::SupportedImageFormat;

pub(super) fn validate_image_payload(
    format: ImageFormat,
    body: &[u8],
) -> Result<(), ImageWriteError> {
    if format.is_valid_payload(body) {
        Ok(())
    } else {
        Err(ImageWriteError::InvalidContent {
            content_type: format.content_type(),
        })
    }
}

pub(super) struct ImageTargetRequest<'a> {
    pub(super) directory: &'a Path,
    pub(super) image_type: &'a str,
    pub(super) format: ImageFormat,
    pub(super) movie_stem: Option<&'a str>,
    pub(super) episode_stem: Option<&'a str>,
    pub(super) image_index: i64,
    pub(super) reuse_existing_path: bool,
    pub(super) blocked_paths: &'a [PathBuf],
}

pub(super) async fn image_target(
    request: ImageTargetRequest<'_>,
) -> Result<PathBuf, ImageWriteError> {
    let ImageTargetRequest {
        directory,
        image_type,
        format,
        movie_stem,
        episode_stem,
        image_index,
        reuse_existing_path,
        blocked_paths,
    } = request;
    let mut comparable_blocked_paths = Vec::with_capacity(blocked_paths.len());
    for path in blocked_paths {
        comparable_blocked_paths.push(canonical_path_for_comparison(path).await?);
    }
    let is_blocked = |path: &Path| {
        comparable_blocked_paths
            .iter()
            .any(|blocked| image_paths_conflict(blocked, path))
    };
    let stems = if image_type.eq_ignore_ascii_case("FANART") && episode_stem.is_some() {
        let (prefixed, generic) =
            canonical_image_stems(image_type, movie_stem, episode_stem, image_index)?;
        prefixed
            .into_iter()
            .chain(std::iter::once(generic))
            .collect()
    } else {
        image_lookup_stems(image_type, movie_stem, episode_stem, image_index)?
    };
    let existing_paths = find_existing_image_paths(directory, &stems, None).await?;
    // A blocked path belongs to another row, so keep looking: this row's own previous file may
    // still be reusable even when an alias sorts before it.
    if reuse_existing_path
        && let Some(existing) = existing_paths.iter().find(|path| !is_blocked(path))
    {
        return Ok(existing.clone());
    }
    if let Some(existing) = existing_paths
        .iter()
        .find(|path| format.matches_path(path) && !is_blocked(path))
    {
        return Ok(existing.clone());
    }
    let (prefixed_stem, generic_stem) =
        canonical_image_stems(image_type, movie_stem, episode_stem, image_index)?;
    let target_stem = if let Some(prefixed_stem) = prefixed_stem {
        let prefixed_exists = existing_paths.iter().any(|path| {
            path.file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case(&prefixed_stem))
        });
        if prefixed_exists || directory_has_multiple_media_files(directory).await? {
            prefixed_stem
        } else {
            generic_stem
        }
    } else {
        generic_stem
    };
    let target = directory.join(format!("{target_stem}.{}", format.extension()));
    if !is_blocked(&target) {
        return Ok(target);
    }
    // The canonical name is already registered by another row. Use the scanning-approved alias
    // for this index instead of sharing that row's file or failing the refresh.
    for stem in scanning_approved_index_stems(image_type, movie_stem, episode_stem, image_index) {
        let candidate = directory.join(format!("{stem}.{}", format.extension()));
        if !is_blocked(&candidate) {
            return Ok(candidate);
        }
    }

    let Some(conflict_free_stem) = conflict_free_image_stem(image_type, episode_stem) else {
        return Err(ImageWriteError::ConcurrentModification(target));
    };
    let conflict_free_stem = if image_index == 0 {
        conflict_free_stem.to_owned()
    } else {
        format!("{conflict_free_stem}{image_index}")
    };
    let conflict_free_target =
        directory.join(format!("{conflict_free_stem}.{}", format.extension()));
    if is_blocked(&conflict_free_target) {
        return Err(ImageWriteError::ConcurrentModification(
            conflict_free_target,
        ));
    }
    Ok(conflict_free_target)
}

/// Registered paths a write of `(image_type, image_index)` must keep away from.
///
/// Every other image row of the item contributes its path, including rows of the *same* type at
/// another index: one item never registers two images on one file, so fanart 1 must not land on
/// the file fanart 4 already owns. The row's own path stays usable so a refresh overwrites its
/// file instead of creating a duplicate next to it.
pub(super) fn blocked_image_paths(
    indexed_images: &[StoredItemImage],
    image_type: &str,
    image_index: i64,
) -> Vec<PathBuf> {
    indexed_images
        .iter()
        .filter(|image| !is_same_image_row(image, image_type, image_index))
        .map(|image| PathBuf::from(&image.local_path))
        .collect()
}

pub(super) fn is_same_image_row(
    image: &StoredItemImage,
    image_type: &str,
    image_index: i64,
) -> bool {
    image.image_type.eq_ignore_ascii_case(image_type) && image.image_index == image_index
}

/// `fanart{k}` / `{movie_stem}-fanart{k}`: the indexed sidecar names the local scanner derives a
/// FANART index from (`image_type_for_stem`/`image_type_for_media`). Episode fanart already writes
/// its canonical `{episode_stem}-fanart{k}` name, so only movie and flat naming needs the alias.
pub(super) fn scanning_approved_index_stems(
    image_type: &str,
    movie_stem: Option<&str>,
    episode_stem: Option<&str>,
    image_index: i64,
) -> Vec<String> {
    if !image_type.eq_ignore_ascii_case("FANART") || image_index <= 0 || episode_stem.is_some() {
        return Vec::new();
    }
    let mut stems = Vec::with_capacity(2);
    if let Some(movie_stem) = movie_stem {
        stems.push(format!("{movie_stem}-fanart{image_index}"));
    }
    stems.push(format!("fanart{image_index}"));
    stems
}

pub(super) fn conflict_free_image_stem(
    image_type: &str,
    episode_stem: Option<&str>,
) -> Option<String> {
    let episode_stem = episode_stem?;
    let suffix = match image_type {
        "FANART" => "fanart",
        "THUMB" => "thumbnail",
        _ => return None,
    };
    Some(format!("{episode_stem}-{suffix}"))
}

/// Whether `path` is registered to a different image row of the item.
///
/// A path registered by another index of the same type is foreign too, so a read for
/// `(image_type, image_index)` must not treat a sibling index's file as its own image.
pub(super) async fn image_path_is_owned_by_other_row(
    indexed_images: &[StoredItemImage],
    image_type: &str,
    image_index: i64,
    path: &Path,
) -> Result<bool, ImageWriteError> {
    let comparable_path = canonical_path_for_comparison(path).await?;
    for image in indexed_images {
        if is_same_image_row(image, image_type, image_index) {
            continue;
        }
        if image_paths_conflict(
            &canonical_path_for_comparison(Path::new(&image.local_path)).await?,
            &comparable_path,
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) async fn canonical_path_for_comparison(path: &Path) -> Result<PathBuf, ImageWriteError> {
    match fs::canonicalize(path).await {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(source) => Err(image_io_error(path, source)),
    }
}

pub(super) fn image_paths_conflict(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    left.parent() == right.parent()
        && left.file_stem().is_some()
        && left
            .file_stem()
            .zip(right.file_stem())
            .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

pub(super) fn is_legacy_episode_fanart_path_for_type(
    image_type: &str,
    episode_stem: Option<&str>,
    image_index: i64,
    path: &Path,
) -> bool {
    image_type.eq_ignore_ascii_case("FANART")
        && episode_stem.is_some_and(|episode_stem| {
            is_legacy_episode_fanart_path(path, episode_stem, image_index)
        })
}

pub(super) fn is_legacy_episode_fanart_path(
    path: &Path,
    episode_stem: &str,
    image_index: i64,
) -> bool {
    let Some(file_stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let legacy_stem = format!("{episode_stem}-thumb");
    let legacy_indexed_stem = if image_index == 0 {
        legacy_stem.clone()
    } else {
        format!("{legacy_stem}{image_index}")
    };
    let legacy_hyphenated_stem = if image_index == 0 {
        legacy_stem
    } else {
        format!("{legacy_stem}-{image_index}")
    };
    file_stem.eq_ignore_ascii_case(&legacy_indexed_stem)
        || file_stem.eq_ignore_ascii_case(&legacy_hyphenated_stem)
}

pub(super) async fn find_image_path_at_index(
    directory: &Path,
    image_type: &str,
    movie_stem: Option<&str>,
    episode_stem: Option<&str>,
    image_index: i64,
) -> Result<Option<PathBuf>, ImageWriteError> {
    let stems = image_lookup_stems(image_type, movie_stem, episode_stem, image_index)?;
    find_existing_image_path(directory, &stems, None).await
}

pub(super) fn find_existing_image_path_in_paths(
    paths: &[PathBuf],
    stems: &[String],
) -> Option<PathBuf> {
    let mut candidates = paths
        .iter()
        .filter(|path| {
            let matches_stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|value| stems.iter().any(|stem| value.eq_ignore_ascii_case(stem)));
            let known_extension = path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| {
                    matches!(
                        value.to_ascii_lowercase().as_str(),
                        "jpg" | "jpeg" | "png" | "webp"
                    )
                });
            matches_stem && known_extension
        })
        .cloned()
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
    stems.iter().find_map(|stem| {
        candidates.iter().find_map(|path| {
            path.file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case(stem))
                .then(|| path.clone())
        })
    })
}

pub(super) async fn read_image_directory_entries(
    directory: &Path,
) -> Result<Vec<PathBuf>, ImageWriteError> {
    let metadata = match fs::symlink_metadata(directory).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(image_io_error(directory, source)),
    };
    if !metadata.is_dir() {
        return Err(ImageWriteError::Io {
            path: directory.to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "image path is not a directory",
            ),
        });
    }
    let mut entries = fs::read_dir(directory)
        .await
        .map_err(|source| image_io_error(directory, source))?;
    let mut paths = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| image_io_error(directory, source))?
    {
        paths.push(entry.path());
    }
    Ok(paths)
}

pub(super) fn image_lookup_stems(
    image_type: &str,
    movie_stem: Option<&str>,
    episode_stem: Option<&str>,
    image_index: i64,
) -> Result<Vec<String>, ImageWriteError> {
    let image_index = image_index.max(0);
    let (legacy_prefixed, legacy_generic) = image_file_stems(image_type, movie_stem, episode_stem)?;
    let (canonical_prefixed, canonical_generic) =
        canonical_image_stems(image_type, movie_stem, episode_stem, image_index)?;
    let mut stems = Vec::with_capacity(8);
    if let Some(stem) = canonical_prefixed {
        stems.push(stem);
    }
    // Keep the scanning-approved index names next to the canonical write name so reads and
    // writes agree on which file index k owns.
    stems.extend(scanning_approved_index_stems(
        image_type,
        movie_stem,
        episode_stem,
        image_index,
    ));
    if let Some(stem) = legacy_prefixed {
        stems.push(indexed_legacy_stem(&stem, image_index));
    }
    stems.push(canonical_generic.clone());
    stems.push(indexed_legacy_stem(&legacy_generic, image_index));
    if image_type.eq_ignore_ascii_case("FANART") && episode_stem.is_some() {
        if let Some(stem) = conflict_free_image_stem(image_type, episode_stem) {
            stems.push(if image_index == 0 {
                stem
            } else {
                format!("{stem}{image_index}")
            });
        }
    }
    if image_index > 0 && image_type.eq_ignore_ascii_case("FANART") {
        stems.push(format!("{canonical_generic}-{image_index}"));
    }
    if image_type.eq_ignore_ascii_case("FANART")
        && let Some(episode_stem) = episode_stem
    {
        let legacy_episode_stem = format!("{episode_stem}-thumb");
        stems.push(indexed_legacy_stem(&legacy_episode_stem, image_index));
        if image_index > 0 {
            stems.push(format!("{legacy_episode_stem}{image_index}"));
        }
    }
    Ok(stems)
}

pub(super) fn canonical_image_stems(
    image_type: &str,
    movie_stem: Option<&str>,
    episode_stem: Option<&str>,
    image_index: i64,
) -> Result<(Option<String>, String), ImageWriteError> {
    let (prefixed, generic) = image_file_stems(image_type, movie_stem, episode_stem)?;
    let canonical = |stem: String| {
        let stem = if image_type.eq_ignore_ascii_case("FANART") && episode_stem.is_none() {
            stem.replace("-fanart", "-backdrop")
                .replace("fanart", "backdrop")
        } else {
            stem
        };
        if image_index == 0 {
            stem
        } else {
            format!("{stem}{image_index}")
        }
    };
    Ok((prefixed.map(canonical), canonical(generic)))
}

pub(super) fn indexed_legacy_stem(stem: &str, image_index: i64) -> String {
    if image_index == 0 {
        stem.to_owned()
    } else {
        format!("{stem}-{image_index}")
    }
}

pub(super) fn image_file_stems(
    image_type: &str,
    movie_stem: Option<&str>,
    episode_stem: Option<&str>,
) -> Result<(Option<String>, String), ImageWriteError> {
    let image_stem = match image_type {
        "POSTER" => "poster",
        "FANART" => "fanart",
        "LOGO" => "logo",
        "THUMB" => "thumb",
        "BANNER" => "banner",
        "DISC" => "disc",
        "ART" => "art",
        "WALLPAPER" => "wallpaper",
        _ => return Err(ImageWriteError::InvalidImageType(image_type.to_owned())),
    };
    let generic_stem = episode_stem
        .map(|episode_stem| format!("{episode_stem}-{image_stem}"))
        .unwrap_or_else(|| image_stem.to_owned());
    let prefixed_stem = movie_stem.map(|movie_stem| format!("{movie_stem}-{image_stem}"));
    Ok((prefixed_stem, generic_stem))
}

pub(super) async fn find_existing_image_path(
    directory: &Path,
    stems: &[String],
    format: Option<ImageFormat>,
) -> Result<Option<PathBuf>, ImageWriteError> {
    Ok(find_existing_image_paths(directory, stems, format)
        .await?
        .into_iter()
        .next())
}

/// Every existing image of `directory` whose stem is one of `stems`, in stem preference order.
///
/// The order lets a caller skip paths another image row already owns and keep looking for a
/// reusable file instead of falling back to a brand-new name.
pub(super) async fn find_existing_image_paths(
    directory: &Path,
    stems: &[String],
    format: Option<ImageFormat>,
) -> Result<Vec<PathBuf>, ImageWriteError> {
    let mut candidates = Vec::new();
    let mut entries = fs::read_dir(directory)
        .await
        .map_err(|source| image_io_error(directory, source))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| image_io_error(directory, source))?
    {
        let path = entry.path();
        let matches_stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .is_some_and(|value| stems.iter().any(|stem| value.eq_ignore_ascii_case(stem)));
        let known_extension = path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "webp"
                )
            });
        let matching_format = format.is_none_or(|format| format.matches_path(&path));
        if matches_stem && known_extension && matching_format {
            candidates.push(path);
        }
    }
    candidates.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
    let mut ordered = Vec::with_capacity(candidates.len());
    for stem in stems {
        for path in &candidates {
            let matches = path
                .file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case(stem));
            if matches && !ordered.contains(path) {
                ordered.push(path.clone());
            }
        }
    }
    Ok(ordered)
}

pub(super) async fn directory_has_multiple_media_files(
    directory: &Path,
) -> Result<bool, ImageWriteError> {
    let mut entries = fs::read_dir(directory)
        .await
        .map_err(|source| image_io_error(directory, source))?;
    let mut media_count = 0;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| image_io_error(directory, source))?
    {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .await
            .map_err(|source| image_io_error(&path, source))?;
        if file_type.is_file()
            && path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| {
                    let value = value.to_ascii_lowercase();
                    crate::application::scanner::SUPPORTED_MOVIE_EXTENSIONS
                        .contains(&value.as_str())
                })
        {
            media_count += 1;
            if media_count > 1 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub async fn write_image_atomically(target: &Path, bytes: &[u8]) -> Result<(), ImageWriteError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let before = image_file_stamp(target).await?;
    let original = match fs::read(target).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(source) => return Err(image_io_error(target, source)),
    };
    let temporary = parent.join(format!(".lux-{}.image.tmp", Uuid::now_v7()));
    register_internal_image_write(&temporary);
    let result = async {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(|source| image_io_error(&temporary, source))?;
        file.write_all(bytes)
            .await
            .map_err(|source| image_io_error(&temporary, source))?;
        file.sync_all()
            .await
            .map_err(|source| image_io_error(&temporary, source))?;
        drop(file);
        let current_stamp = image_file_stamp(target).await?;
        let current = match fs::read(target).await {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => return Err(image_io_error(target, source)),
        };
        let unchanged = match (&before, current.as_ref()) {
            (None, None) => true,
            (Some(before), Some(current)) => current == &original && current_stamp == Some(*before),
            _ => false,
        };
        if !unchanged {
            return Err(ImageWriteError::ConcurrentModification(target.to_owned()));
        }
        register_internal_image_write(target);
        fs::rename(&temporary, target)
            .await
            .map_err(|source| image_io_error(target, source))?;
        let directory = fs::File::open(parent)
            .await
            .map_err(|source| image_io_error(parent, source))?;
        directory
            .sync_all()
            .await
            .map_err(|source| image_io_error(parent, source))?;
        finalize_internal_image_write(target, image_file_stamp(target).await.ok().flatten(), bytes);
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

pub(super) type ImageFileStamp = crate::application::internal_write::FileStamp;

pub(super) async fn image_file_stamp(
    path: &Path,
) -> Result<Option<ImageFileStamp>, ImageWriteError> {
    if let Ok(metadata) = fs::symlink_metadata(path).await
        && metadata.file_type().is_symlink()
    {
        return Err(ImageWriteError::SymlinkTarget(path.to_owned()));
    }
    crate::application::internal_write::file_stamp(path)
        .await
        .map_err(|source| image_io_error(path, source))
}

pub(super) async fn reject_metadata_symlinks(path: &Path) -> Result<(), ImageWriteError> {
    let mut current = Some(path.to_owned());
    while let Some(candidate) = current {
        match fs::symlink_metadata(&candidate).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ImageWriteError::SymlinkTarget(candidate));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(ImageWriteError::Io {
                    path: candidate,
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "metadata path component is not a directory",
                    ),
                });
            }
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                current = candidate.parent().map(Path::to_owned);
            }
            Err(source) => return Err(image_io_error(&candidate, source)),
        }
    }
    Ok(())
}

pub(super) fn content_tag(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn current_unix_timestamp() -> i64 {
    crate::clock::unix_timestamp()
}

pub(crate) fn image_candidate_key(source: &str, image_type: &str, image_url: &str) -> String {
    let material = format!("{source}\0{image_type}\0{image_url}");
    content_tag(material.as_bytes())
}

pub(crate) fn image_no_candidate_key(source: &str, image_type: &str, provider_id: &str) -> String {
    image_candidate_key(source, image_type, &format!("__NO_IMAGE__\0{provider_id}"))
}

pub(super) fn image_retry_delay_seconds(attempt_count: u32) -> i64 {
    let exponent = attempt_count.saturating_sub(1).min(8);
    let multiplier = 1_i64.checked_shl(exponent).unwrap_or(i64::MAX);
    IMAGE_RETRY_BASE_SECONDS
        .saturating_mul(multiplier)
        .min(IMAGE_RETRY_MAX_SECONDS)
}

pub(super) fn image_attempt_failure(
    error: &ImageWriteError,
    now: i64,
    attempt_count: u32,
) -> (&'static str, Option<i64>, &'static str) {
    match error {
        ImageWriteError::UpstreamStatus { status } if retryable_image_status(*status) => (
            "FAILED",
            Some(now.saturating_add(image_retry_delay_seconds(attempt_count))),
            "TRANSIENT_FAILURE",
        ),
        ImageWriteError::UpstreamStatus { status: 404 | 410 } => {
            ("UNAVAILABLE", None, "UPSTREAM_NOT_FOUND")
        }
        ImageWriteError::UpstreamStatus { .. } => ("UNAVAILABLE", None, "UPSTREAM_PERMANENT"),
        ImageWriteError::InvalidUrl(_)
        | ImageWriteError::UnsupportedContentType { .. }
        | ImageWriteError::InvalidContent { .. }
        | ImageWriteError::TooLarge { .. } => ("UNAVAILABLE", None, "INVALID_IMAGE"),
        ImageWriteError::Download(_)
        | ImageWriteError::ConcurrentModification(_)
        | ImageWriteError::Io { .. } => (
            "FAILED",
            Some(now.saturating_add(image_retry_delay_seconds(attempt_count))),
            "TRANSIENT_FAILURE",
        ),
        ImageWriteError::InvalidConfiguration(_)
        | ImageWriteError::InvalidImageType(_)
        | ImageWriteError::ClientBuild(_)
        | ImageWriteError::ItemNotFound
        | ImageWriteError::PathOutsideRoot(_)
        | ImageWriteError::SymlinkTarget(_)
        | ImageWriteError::AttemptInProgress
        | ImageWriteError::Storage(_) => ("FAILED", None, "PERMANENT_FAILURE"),
    }
}

/// A registration path taken by another index of the same type is a concurrent modification: the
/// next refresh re-reads the blocked paths and picks another file, so it stays retryable instead
/// of being recorded as a permanent storage failure.
pub(super) fn image_row_write_error(target: &Path, error: StorageError) -> ImageWriteError {
    match error {
        StorageError::Conflict(_) => ImageWriteError::ConcurrentModification(target.to_owned()),
        other => ImageWriteError::Storage(other),
    }
}

pub(super) fn image_io_error(path: &Path, source: std::io::Error) -> ImageWriteError {
    ImageWriteError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Upper bound on cached image resolutions.
///
/// An entry is a handful of small strings and one [`PathBuf`], so the cap keeps the worst case in
/// the low single-digit megabytes while still covering the images of a large browsing session.
pub(super) const IMAGE_RESOLUTION_CACHE_CAPACITY: usize = 4096;

/// Cache key for one resolved item image candidate.
///
/// `content_tag` is the sha256 of the stored bytes, so replacing or rescraping an image produces a
/// different key instead of a stale hit. The local path and library root are deliberately *not*
/// part of the key: they are re-checked against the current database row on every lookup, so an
/// out-of-band `item_images.local_path` update is never served from the cache.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct ImageResolutionKey {
    pub(super) image_id: String,
    pub(super) content_tag: Option<String>,
}

impl ImageResolutionKey {
    fn for_candidate(candidate: &StoredItemImageCandidate) -> Self {
        Self {
            image_id: candidate.id.clone(),
            content_tag: candidate.content_tag.clone(),
        }
    }
}

/// A candidate that already passed the root containment checks, plus the file identity observed
/// when it did. Only results that passed those checks are ever stored here.
#[derive(Clone, Debug)]
pub(super) struct ResolvedItemImage {
    pub(super) local_path: String,
    pub(super) root_path: String,
    pub(super) canonical_path: PathBuf,
    pub(super) content_type: &'static str,
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) size: u64,
    pub(super) modified: Option<(u64, u32)>,
}

impl ResolvedItemImage {
    /// True when the database row still points at the path and root this entry was validated for.
    fn matches(&self, local_path: &str, root_path: &str) -> bool {
        self.local_path == local_path && self.root_path == root_path
    }

    /// True when `metadata` still describes the exact file that was validated.
    ///
    /// Reusing the cached canonical path is only safe while the path resolves to the same inode
    /// with the same stamp, so a replaced, rewritten, or deleted image always falls back to the
    /// full canonicalize + containment path. `metadata` must come from `lstat`, so a poster that
    /// was replaced by a symlink is not mistaken for the validated file.
    fn still_current(&self, metadata: &std::fs::Metadata) -> bool {
        metadata.file_type().is_file()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
            && metadata.len() == self.size
            && modified_stamp(metadata) == self.modified
    }
}

pub(super) fn modified_stamp(metadata: &std::fs::Metadata) -> Option<(u64, u32)> {
    metadata.modified().ok().and_then(|time| {
        time.duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
    })
}

#[derive(Default)]
pub(super) struct ImageResolutionCache {
    entries: HashMap<ImageResolutionKey, ResolvedItemImage>,
    insertion_order: VecDeque<ImageResolutionKey>,
}

impl ImageResolutionCache {
    pub(super) fn get(&self, key: &ImageResolutionKey) -> Option<&ResolvedItemImage> {
        self.entries.get(key)
    }

    pub(super) fn insert(&mut self, key: ImageResolutionKey, image: ResolvedItemImage) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = image;
            return;
        }
        while self.entries.len() >= IMAGE_RESOLUTION_CACHE_CAPACITY {
            let Some(evicted) = self.insertion_order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }
        self.insertion_order.push_back(key.clone());
        self.entries.insert(key, image);
    }

    fn remove(&mut self, key: &ImageResolutionKey) {
        if self.entries.remove(key).is_none() {
            return;
        }
        if let Some(position) = self.insertion_order.iter().position(|entry| entry == key) {
            self.insertion_order.remove(position);
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The canonical metadata root together with the directory identity it was canonicalized from.
///
/// The identity is re-checked with one `stat` per resolution, so a metadata directory that is
/// removed, recreated, or re-pointed through a symlink is canonicalized again instead of being
/// compared against a stale path for the rest of the process lifetime.
#[derive(Clone, Debug)]
pub(super) struct CachedMetadataRoot {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[derive(Default)]
pub(super) struct ImageResolutionState {
    cache: StdMutex<ImageResolutionCache>,
    canonical_metadata_root: StdMutex<Option<CachedMetadataRoot>>,
    #[cfg(test)]
    path_validations: AtomicUsize,
    #[cfg(test)]
    cache_hits: AtomicUsize,
    #[cfg(test)]
    metadata_root_canonicalizations: AtomicUsize,
}

pub(super) fn resolution_lock<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn resolved_image(
    candidate: &StoredItemImageCandidate,
    canonical_path: &Path,
    content_type: &'static str,
    metadata: &std::fs::Metadata,
) -> ResolvedImage {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    let etag = format!(
        "\"{}-{}-{}\"",
        metadata.len(),
        modified.map(|value| value.as_secs()).unwrap_or_default(),
        modified
            .map(|value| value.subsec_nanos())
            .unwrap_or_default()
    );
    ResolvedImage {
        id: candidate.id.clone(),
        image_type: candidate.image_type.clone(),
        path: canonical_path.to_owned(),
        content_type,
        content_length: metadata.len(),
        etag,
        content_tag: candidate.content_tag.clone(),
        width: candidate.width,
        height: candidate.height,
    }
}

#[derive(Clone)]
pub struct ImageService {
    database: Database,
    access: MediaAccessService,
    config_dir: PathBuf,
    resolution: Arc<ImageResolutionState>,
}

impl ImageService {
    pub fn new(database: Database, access: MediaAccessService, config_dir: PathBuf) -> Self {
        Self {
            database,
            access,
            config_dir,
            resolution: Arc::new(ImageResolutionState::default()),
        }
    }

    /// Canonical metadata root, canonicalized once per service instance and revalidated cheaply.
    ///
    /// `config_dir` is fixed for the process (it comes from the environment at startup), so a
    /// successful canonicalization is reused instead of being repeated for every image request.
    /// The cached value carries the directory identity of the configured metadata root and is
    /// verified with one `stat` per resolution: when the directory is removed, recreated, or
    /// re-pointed through a symlink, it is canonicalized again. Failures are not cached either, so
    /// a metadata directory created after startup is still picked up.
    async fn canonical_metadata_root(&self) -> Option<PathBuf> {
        let configured = metadata_root(&self.config_dir);
        let cached = resolution_lock(&self.resolution.canonical_metadata_root).clone();
        if let Some(cached) = cached {
            let current = fs::metadata(&configured).await.ok();
            if current.is_some_and(|metadata| {
                metadata.is_dir()
                    && metadata.dev() == cached.device
                    && metadata.ino() == cached.inode
            }) {
                return Some(cached.path);
            }
            *resolution_lock(&self.resolution.canonical_metadata_root) = None;
        }
        #[cfg(test)]
        self.resolution
            .metadata_root_canonicalizations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let canonical = fs::canonicalize(&configured).await.ok()?;
        let metadata = fs::metadata(&configured).await.ok()?;
        if !metadata.is_dir() {
            return None;
        }
        *resolution_lock(&self.resolution.canonical_metadata_root) = Some(CachedMetadataRoot {
            path: canonical.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
        });
        Some(canonical)
    }

    /// Returns the cached resolution for `candidate` while it is still trustworthy.
    ///
    /// A hit costs one `lstat` plus one `realpath` instead of the full candidate validation. When
    /// the file cannot be inspected, its identity/stamp changed, or its path no longer resolves to
    /// the validated location, the entry is dropped and the caller falls back to the full
    /// canonicalize + containment check, so a deleted, replaced, relocated, or newly escaping path
    /// is never served from a stale entry.
    async fn cached_resolution(
        &self,
        candidate: &StoredItemImageCandidate,
    ) -> Option<ResolvedImage> {
        let key = ImageResolutionKey::for_candidate(candidate);
        let cached = {
            let cache = resolution_lock(&self.resolution.cache);
            cache
                .get(&key)
                .filter(|image| image.matches(&candidate.local_path, &candidate.root_path))
                .cloned()
        }?;
        let metadata = match fs::symlink_metadata(&cached.canonical_path).await {
            Ok(metadata) => metadata,
            Err(_) => {
                self.forget_resolution(&key);
                return None;
            }
        };
        if !cached.still_current(&metadata) || !self.cached_path_still_contained(&cached).await {
            self.forget_resolution(&key);
            return None;
        }
        #[cfg(test)]
        self.resolution
            .cache_hits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(resolved_image(
            candidate,
            &cached.canonical_path,
            cached.content_type,
            &metadata,
        ))
    }

    /// Re-proves that a cached path still resolves inside the roots it was validated against.
    ///
    /// The parent directory of a validated canonical path is canonical itself and a prefix of a
    /// path that passed the containment check, so canonicalizing it again has to return the very
    /// same path. Any ancestor replaced by a symlink - including directories several levels above
    /// the file, whose child inode is unchanged - changes that result and forces the caller back
    /// through the full canonicalize + containment path, so a cache hit can never release a path
    /// the cold path would reject.
    async fn cached_path_still_contained(&self, cached: &ResolvedItemImage) -> bool {
        let Some(parent) = cached.canonical_path.parent() else {
            return false;
        };
        fs::canonicalize(parent)
            .await
            .is_ok_and(|resolved| resolved.as_path() == parent)
    }

    fn remember_resolution(&self, key: ImageResolutionKey, image: ResolvedItemImage) {
        resolution_lock(&self.resolution.cache).insert(key, image);
    }
    fn forget_resolution(&self, key: &ImageResolutionKey) {
        resolution_lock(&self.resolution.cache).remove(key);
    }

    #[cfg(test)]
    pub(super) fn path_validation_count(&self) -> usize {
        self.resolution
            .path_validations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn cached_resolution_count(&self) -> usize {
        resolution_lock(&self.resolution.cache).len()
    }

    #[cfg(test)]
    pub(super) fn metadata_root_canonicalization_count(&self) -> usize {
        self.resolution
            .metadata_root_canonicalizations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn cache_hit_count(&self) -> usize {
        self.resolution
            .cache_hits
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn resolve(
        &self,
        principal: AccessPrincipal,
        item_id: &str,
        image_type: &str,
        image_index: i64,
    ) -> Result<Option<ResolvedImage>, ImageError> {
        if !self.access.can_view_item(principal, item_id).await? {
            return Ok(None);
        }
        let candidates = self
            .database
            .list_item_image_candidates(item_id, image_type, image_index)
            .await?;
        self.resolve_candidates(candidates).await
    }

    pub async fn resolve_tagged(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        tag: &str,
    ) -> Result<Option<ResolvedImage>, ImageError> {
        let candidates = self
            .database
            .list_item_image_candidates(item_id, image_type, image_index)
            .await?
            .into_iter()
            .filter(|candidate| candidate.id == tag)
            .collect();
        self.resolve_candidates(candidates).await
    }

    pub(crate) async fn resolve_filmly_compat(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
    ) -> Result<Option<ResolvedImage>, ImageError> {
        let candidates = self
            .database
            .list_item_image_candidates(item_id, image_type, image_index)
            .await?;
        self.resolve_candidates(candidates).await
    }

    pub(super) async fn resolve_candidates(
        &self,
        candidates: Vec<StoredItemImageCandidate>,
    ) -> Result<Option<ResolvedImage>, ImageError> {
        if candidates.is_empty() {
            return Ok(None);
        }

        let mut metadata_root: Option<Option<PathBuf>> = None;
        let mut canonical_roots = HashMap::<PathBuf, Option<PathBuf>>::new();
        let mut canonical_paths = HashMap::<PathBuf, Option<PathBuf>>::new();
        let mut saw_outside_root = false;
        for candidate in candidates {
            if let Some(image) = self.cached_resolution(&candidate).await {
                return Ok(Some(image));
            }
            let path = PathBuf::from(&candidate.local_path);
            let canonical_path = if let Some(canonical_path) = canonical_paths.get(&path) {
                canonical_path.clone()
            } else {
                #[cfg(test)]
                self.resolution
                    .path_validations
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let canonical_path = fs::canonicalize(&path).await.ok();
                canonical_paths.insert(path, canonical_path.clone());
                canonical_path
            };
            let Some(canonical_path) = canonical_path else {
                continue;
            };
            let root_path = PathBuf::from(&candidate.root_path);
            let canonical_root = if let Some(canonical_root) = canonical_roots.get(&root_path) {
                canonical_root.clone()
            } else {
                let canonical_root = fs::canonicalize(&root_path).await.ok();
                canonical_roots.insert(root_path, canonical_root.clone());
                canonical_root
            };
            let in_media_root = canonical_root
                .as_ref()
                .is_some_and(|root| canonical_path.starts_with(root) && canonical_path != *root);
            let in_metadata_root = if in_media_root {
                false
            } else {
                let resolved_metadata_root = match &metadata_root {
                    Some(root) => root,
                    None => metadata_root.insert(self.canonical_metadata_root().await),
                };
                resolved_metadata_root
                    .as_ref()
                    .is_some_and(|root| canonical_path.starts_with(root) && canonical_path != *root)
            };
            if !in_media_root && !in_metadata_root {
                saw_outside_root = true;
                continue;
            }
            let metadata =
                fs::metadata(&canonical_path)
                    .await
                    .map_err(|source| ImageError::Io {
                        path: canonical_path.clone(),
                        source,
                    })?;
            if !metadata.is_file() {
                return Ok(None);
            }
            if metadata.len() > MAX_IMAGE_BYTES {
                return Err(ImageError::TooLarge {
                    path: canonical_path,
                    size: metadata.len(),
                });
            }
            let Some(content_type) = content_type(&canonical_path) else {
                return Ok(None);
            };
            // Only a candidate that just passed the root containment checks is cached. The entry
            // records the file identity so a later hit can prove the path still resolves to the
            // file that was validated, and [`Self::cached_path_still_contained`] re-proves the
            // containment itself.
            self.remember_resolution(
                ImageResolutionKey::for_candidate(&candidate),
                ResolvedItemImage {
                    local_path: candidate.local_path.clone(),
                    root_path: candidate.root_path.clone(),
                    canonical_path: canonical_path.clone(),
                    content_type,
                    device: metadata.dev(),
                    inode: metadata.ino(),
                    size: metadata.len(),
                    modified: modified_stamp(&metadata),
                },
            );
            return Ok(Some(resolved_image(
                &candidate,
                &canonical_path,
                content_type,
                &metadata,
            )));
        }

        if saw_outside_root {
            return Err(ImageError::Forbidden);
        }
        Ok(None)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedImage {
    pub id: String,
    pub image_type: String,
    pub path: PathBuf,
    pub content_type: &'static str,
    pub content_length: u64,
    pub etag: String,
    pub content_tag: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

pub fn normalize_image_type(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "poster" | "primary" => Some("POSTER"),
        "fanart" | "fan-art" | "backdrop" => Some("FANART"),
        "logo" | "clearlogo" => Some("LOGO"),
        "thumb" | "thumbnail" => Some("THUMB"),
        "banner" => Some("BANNER"),
        "disc" | "discart" => Some("DISC"),
        "art" | "artwork" => Some("ART"),
        "wallpaper" => Some("WALLPAPER"),
        _ => None,
    }
}

pub(crate) fn is_fallback_image_source(source: &str) -> bool {
    source.eq_ignore_ascii_case("FFMPEG")
        || source.eq_ignore_ascii_case("FFMPEG_FALLBACK")
        || source.eq_ignore_ascii_case("STRM_FFMPEG")
}

pub(super) async fn indexed_image_path_is_fallback(
    indexed_images: &[StoredItemImage],
    image_type: &str,
    image_index: i64,
    path: &Path,
) -> Result<bool, ImageWriteError> {
    let comparable_path = canonical_path_for_comparison(path).await?;
    for image in indexed_images {
        if image.image_type.eq_ignore_ascii_case(image_type)
            && image.image_index == image_index
            && is_fallback_image_source(&image.source)
            && canonical_path_for_comparison(Path::new(&image.local_path)).await? == comparable_path
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn content_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

#[derive(Debug)]
pub enum ImageError {
    Forbidden,
    TooLarge {
        path: PathBuf,
        size: u64,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Storage(StorageError),
}

impl fmt::Display for ImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden => formatter.write_str("image path is outside the allowed image roots"),
            Self::TooLarge { path, size } => {
                write!(
                    formatter,
                    "image '{}' is too large: {size} bytes",
                    path.display()
                )
            }
            Self::Io { path, source } => {
                write!(formatter, "image path '{}': {source}", path.display())
            }
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Storage(error) => Some(error),
            Self::Forbidden | Self::TooLarge { .. } => None,
        }
    }
}

impl From<StorageError> for ImageError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<AccessError> for ImageError {
    fn from(error: AccessError) -> Self {
        match error {
            AccessError::Storage(error) => Self::Storage(error),
        }
    }
}

#[derive(Debug)]
pub enum ImageWriteError {
    InvalidConfiguration(String),
    InvalidImageType(String),
    InvalidUrl(String),
    ClientBuild(String),
    Download(String),
    UpstreamStatus {
        status: u16,
    },
    UnsupportedContentType {
        content_type: String,
    },
    InvalidContent {
        content_type: &'static str,
    },
    TooLarge {
        size: u64,
        max: u64,
    },
    ItemNotFound,
    PathOutsideRoot(PathBuf),
    SymlinkTarget(PathBuf),
    ConcurrentModification(PathBuf),
    AttemptInProgress,
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Storage(StorageError),
}

impl fmt::Display for ImageWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(message) => formatter.write_str(message),
            Self::InvalidImageType(value) => write!(formatter, "unsupported image type: {value}"),
            Self::InvalidUrl(message) => write!(formatter, "invalid image URL: {message}"),
            Self::ClientBuild(message) => write!(formatter, "image HTTP client: {message}"),
            Self::Download(message) => write!(formatter, "image download failed: {message}"),
            Self::UpstreamStatus { status } => {
                write!(formatter, "image service returned HTTP {status}")
            }
            Self::UnsupportedContentType { content_type } => {
                write!(formatter, "unsupported image content type: {content_type}")
            }
            Self::InvalidContent { content_type } => {
                write!(formatter, "image content is invalid for {content_type}")
            }
            Self::TooLarge { size, max } => {
                write!(
                    formatter,
                    "image is too large: {size} bytes, maximum is {max}"
                )
            }
            Self::ItemNotFound => formatter.write_str("media item has no local source"),
            Self::PathOutsideRoot(path) => {
                write!(
                    formatter,
                    "image path '{}' is outside the allowed image roots",
                    path.display()
                )
            }
            Self::SymlinkTarget(path) => {
                write!(
                    formatter,
                    "refusing to replace image symlink '{}'",
                    path.display()
                )
            }
            Self::ConcurrentModification(path) => {
                write!(
                    formatter,
                    "image changed while writing '{}'",
                    path.display()
                )
            }
            Self::AttemptInProgress => formatter.write_str("image download is already in progress"),
            Self::Io { path, source } => {
                write!(formatter, "image path '{}': {source}", path.display())
            }
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ImageWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Storage(error) => Some(error),
            Self::InvalidConfiguration(_)
            | Self::InvalidImageType(_)
            | Self::InvalidUrl(_)
            | Self::ClientBuild(_)
            | Self::Download(_)
            | Self::UpstreamStatus { .. }
            | Self::UnsupportedContentType { .. }
            | Self::InvalidContent { .. }
            | Self::TooLarge { .. }
            | Self::ItemNotFound
            | Self::PathOutsideRoot(_)
            | Self::SymlinkTarget(_)
            | Self::ConcurrentModification(_)
            | Self::AttemptInProgress => None,
        }
    }
}

impl From<StorageError> for ImageWriteError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

pub(super) fn is_allowed_scraper_image_url(value: &str, allow_loopback_http: bool) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let literal_address = match url.host() {
        Some(url::Host::Ipv4(address)) => Some(IpAddr::V4(address)),
        Some(url::Host::Ipv6(address)) => Some(IpAddr::V6(address)),
        _ => None,
    };
    let loopback_hostname = host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost");
    let loopback_http = allow_loopback_http
        && url.scheme().eq_ignore_ascii_case("http")
        && (literal_address.is_some_and(|address| address.is_loopback()) || loopback_hostname);
    if literal_address.is_some_and(crate::application::remote_url_policy::is_private_or_reserved)
        && !loopback_http
    {
        return false;
    }
    if loopback_hostname {
        return loopback_http;
    }
    (url.scheme().eq_ignore_ascii_case("https") || loopback_http)
        && !host.is_empty()
        && url.username().is_empty()
        && url.password().is_none()
        && (url.port().is_none() || loopback_http)
        && !url.path().is_empty()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// One address set that a direct image download may connect to, checked once per attempt.
///
/// The value is the result of a security check, so dropping it silently would let a caller fetch
/// the URL through an unpinned client. Callers must pin it onto the request client.
#[must_use = "a checked image host must pin the request it was checked for"]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PinnedImageHost {
    /// The URL host is an IP literal the policy already approved. The request cannot resolve
    /// anything, so no DNS override is needed.
    IpLiteral,
    /// The URL host is a name. Every address it resolved to was checked and the request must
    /// connect only to this set, never to a fresh DNS answer.
    Resolved {
        /// The host exactly as the request carries it, including a trailing root dot, so the
        /// client's DNS override matches the name hyper asks the resolver for.
        host: String,
        addresses: Vec<SocketAddr>,
    },
}

/// What the address policy already knows about an image URL host before any DNS lookup.
#[derive(Debug)]
pub(super) enum ImageUrlHost {
    /// An approved IP literal.
    Literal,
    /// A name that still has to be resolved and checked.
    Name {
        /// The host exactly as the request carries it; also the client's pin key.
        request_host: String,
        /// The same name without one trailing root dot, for policy comparisons and messages.
        name: String,
    },
}

/// Classifies the URL host and applies the checks that need no DNS lookup.
pub(super) fn classify_image_url_host(
    url: &Url,
    allow_loopback_http: bool,
) -> Result<ImageUrlHost, ImageWriteError> {
    let Some(host) = OutboundHost::from_url(url) else {
        return Err(ImageWriteError::InvalidUrl(
            "image URL must include a host".to_owned(),
        ));
    };
    if let Some(address) = host.literal_address() {
        return if image_address_allowed(address, allow_loopback_http) {
            Ok(ImageUrlHost::Literal)
        } else {
            Err(ImageWriteError::InvalidUrl(
                "image URL points at a non-public address".to_owned(),
            ))
        };
    }
    let OutboundHost::Domain {
        request_host,
        normalized,
    } = host
    else {
        // `literal_address` handles both literal variants above.
        return Err(ImageWriteError::InvalidUrl(
            "image URL must include a host".to_owned(),
        ));
    };
    // At most one trailing root dot and no empty label: `images..example` is not a name a policy
    // may compare, and `images.example..` is not the same authority as `images.example.` either.
    if normalized.split('.').any(str::is_empty) || request_host.ends_with("..") {
        return Err(ImageWriteError::InvalidUrl(
            "image URL must include a usable host".to_owned(),
        ));
    }
    // A trailing root dot or ASCII case must not turn a reserved name into a public one.
    if domain_matches_any(&normalized, &LOCAL_HOST_SUFFIXES) && !allow_loopback_http {
        return Err(ImageWriteError::InvalidUrl(format!(
            "image host {request_host} is a reserved local name"
        )));
    }
    Ok(ImageUrlHost::Name {
        request_host,
        name: normalized,
    })
}

pub(super) fn image_address_allowed(address: IpAddr, allow_loopback_http: bool) -> bool {
    !is_private_or_reserved(address) || (allow_loopback_http && address.is_loopback())
}

/// Rejects image targets that live on private or reserved addresses and returns the address set a
/// direct download must be pinned to.
///
/// Host literals are classified directly. A hostname is resolved once here and **every** candidate
/// must be public: one private record in a multi-address answer rejects the whole host. The checked
/// addresses are what the request connects to, so the second DNS lookup a plain client would do
/// between the check and the TCP connection cannot be rebound inward. The HTTP client does not
/// follow redirects, so a public host cannot bounce the request inward either.
pub(super) async fn resolve_and_pin_image_host(
    url: &Url,
    allow_loopback_http: bool,
    lookup: &dyn HostResolver,
) -> Result<PinnedImageHost, ImageWriteError> {
    let (request_host, name) = match classify_image_url_host(url, allow_loopback_http)? {
        ImageUrlHost::Literal => return Ok(PinnedImageHost::IpLiteral),
        ImageUrlHost::Name { request_host, name } => (request_host, name),
    };
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ImageWriteError::InvalidUrl("image URL has no usable port".to_owned()))?;
    let addresses = resolve_checked_addresses(lookup, &request_host, port, |address| {
        image_address_allowed(address, allow_loopback_http)
    })
    .await
    .map_err(|error| match error {
        HostResolutionError::Lookup(error) => ImageWriteError::Download(error.to_string()),
        HostResolutionError::Check(AddressCheckError::Empty) => {
            ImageWriteError::Download(format!("image host {name} did not resolve"))
        }
        HostResolutionError::Check(AddressCheckError::Rejected) => ImageWriteError::InvalidUrl(
            format!("image host {name} resolves to a non-public address"),
        ),
    })?;
    Ok(PinnedImageHost::Resolved {
        host: request_host,
        addresses,
    })
}

/// Checks a proxied image target without resolving it.
///
/// With a remote-DNS proxy the final TCP connection and its lookup happen inside the proxy, so a
/// host-side pin cannot reach it. The pre-check therefore rejects private or reserved literals and
/// reserved local names, which never belong behind a proxy, and returns the classification so the
/// caller can still try one best-effort local lookup.
pub(super) fn check_proxied_image_host(
    url: &Url,
    allow_loopback_http: bool,
) -> Result<ImageUrlHost, ImageWriteError> {
    classify_image_url_host(url, allow_loopback_http)
}

/// A best-effort local lookup for a target a proxy will resolve itself.
///
/// A name this process can already resolve to a private or reserved address is rejected instead of
/// being forwarded to the proxy. A name that only the proxy can resolve - or that does not answer
/// within the bound - is left to the proxy, which owns the final remote DNS boundary.
pub(super) async fn check_proxied_image_host_locally(
    url: &Url,
    host: ImageUrlHost,
    allow_loopback_http: bool,
    lookup: &dyn HostResolver,
) -> Result<(), ImageWriteError> {
    let ImageUrlHost::Name { request_host, name } = host else {
        return Ok(());
    };
    let Some(port) = url.port_or_known_default() else {
        return Ok(());
    };
    let check = resolve_checked_addresses(lookup, &request_host, port, |address| {
        image_address_allowed(address, allow_loopback_http)
    });
    match tokio::time::timeout(IMAGE_PROXY_LOCAL_DNS_CHECK, check).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(HostResolutionError::Check(AddressCheckError::Rejected))) => {
            Err(ImageWriteError::InvalidUrl(format!(
                "image host {name} resolves to a non-public address"
            )))
        }
        // Only the proxy can resolve this name, it answered with nothing, or it was too slow to
        // check here.
        Ok(Err(_)) | Err(_) => Ok(()),
    }
}

pub(super) fn retryable_image_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}
pub(super) fn image_download_retry_delay(retry_count: u32) -> Duration {
    let exponent = retry_count.saturating_sub(1).min(31);
    let factor = 1_u32.checked_shl(exponent).unwrap_or(u32::MAX);
    IMAGE_RETRY_BASE_DELAY
        .checked_mul(factor)
        .unwrap_or(IMAGE_RETRY_MAX_DELAY)
        .min(IMAGE_RETRY_MAX_DELAY)
}
