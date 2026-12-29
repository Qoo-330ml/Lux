use std::ffi::{OsStr, OsString};

use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedMovieFilename {
    pub title: String,
    pub sort_title: String,
    pub production_year: Option<i32>,
    pub edition_name: Option<String>,
    pub quality_label: Option<String>,
    pub provider_ids: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedEpisodeFilename {
    pub title: String,
    pub sort_title: String,
    pub production_year: Option<i32>,
    pub season: u32,
    pub episode: u32,
    pub absolute_number: Option<u32>,
    pub edition_name: Option<String>,
    pub quality_label: Option<String>,
    pub provider_ids: BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
pub(super) enum MixedClassification {
    Movie,
    Episode,
    Unresolved,
}

pub(super) enum ManifestFilenameInput {
    MovieLibrary,
    SeriesLibrary,
    HomeVideos,
    LegacyMixed(Option<MixedClassification>),
    PreparedMixed(MixedManifestClassification),
}

impl ManifestFilenameInput {
    pub(super) fn is_movie(&self) -> bool {
        matches!(
            self,
            Self::MovieLibrary
                | Self::LegacyMixed(Some(MixedClassification::Movie))
                | Self::PreparedMixed(MixedManifestClassification::Movie(_))
        )
    }
}

pub(super) enum PreparedManifestFilename {
    Movie(ParsedMovieFilename),
    Episode(ParsedEpisodeFilename),
    Unresolved,
    HomeVideo,
}

pub(super) enum MixedManifestClassification {
    Movie(Option<ParsedMovieFilename>),
    Episode(Option<ParsedEpisodeFilename>),
    Unresolved,
}

pub(super) fn prepare_manifest_filename(
    filename: &str,
    input: ManifestFilenameInput,
) -> Option<PreparedManifestFilename> {
    prepare_manifest_filename_with_variant_suffix(filename, input, None)
}

pub(super) fn prepare_manifest_filename_with_variant_suffix(
    filename: &str,
    input: ManifestFilenameInput,
    inferred_suffix: Option<&str>,
) -> Option<PreparedManifestFilename> {
    if input.is_movie()
        && let Some(suffix) = inferred_suffix
    {
        return parse_movie_filename_with_variant_suffix(filename, suffix)
            .map(PreparedManifestFilename::Movie);
    }
    match input {
        ManifestFilenameInput::MovieLibrary => {
            let parsed_name = parse_movie_filename(filename);
            Some(parsed_name.map_or(
                PreparedManifestFilename::Unresolved,
                PreparedManifestFilename::Movie,
            ))
        }
        ManifestFilenameInput::SeriesLibrary => {
            let parsed_name = parse_episode_filename(filename);
            Some(parsed_name.map_or(
                PreparedManifestFilename::Unresolved,
                PreparedManifestFilename::Episode,
            ))
        }
        ManifestFilenameInput::HomeVideos => Some(PreparedManifestFilename::HomeVideo),
        ManifestFilenameInput::LegacyMixed(preclassified) => match preclassified? {
            MixedClassification::Movie => {
                parse_movie_filename(filename).map(PreparedManifestFilename::Movie)
            }
            MixedClassification::Episode => {
                parse_episode_filename(filename).map(PreparedManifestFilename::Episode)
            }
            MixedClassification::Unresolved => Some(PreparedManifestFilename::Unresolved),
        },
        ManifestFilenameInput::PreparedMixed(classification) => match classification {
            MixedManifestClassification::Movie(parsed) => {
                parsed.map(PreparedManifestFilename::Movie)
            }
            MixedManifestClassification::Episode(parsed) => {
                parsed.map(PreparedManifestFilename::Episode)
            }
            MixedManifestClassification::Unresolved => Some(PreparedManifestFilename::Unresolved),
        },
    }
}

const MAX_NFO_ROOT_PROBE_BYTES: u64 = 4_096;
const MAX_MIXED_CLASSIFICATION_CACHE_ENTRIES: usize = 8_192;

#[derive(Default)]
pub(super) struct MixedClassificationCache {
    pub(super) nfo_exists: HashMap<PathBuf, bool>,
    pub(super) nfo_roots: HashMap<(PathBuf, String), bool>,
}

pub(super) async fn classify_mixed_file(
    root: &Path,
    path: &Path,
    cache: &mut MixedClassificationCache,
) -> MixedClassification {
    match classify_mixed_file_with_parsed_name(root, path, cache, false).await {
        MixedManifestClassification::Movie(_) => MixedClassification::Movie,
        MixedManifestClassification::Episode(_) => MixedClassification::Episode,
        MixedManifestClassification::Unresolved => MixedClassification::Unresolved,
    }
}

pub(super) async fn classify_mixed_manifest_file(
    root: &Path,
    path: &Path,
    cache: &mut MixedClassificationCache,
) -> MixedManifestClassification {
    classify_mixed_file_with_parsed_name(root, path, cache, true).await
}

pub(super) async fn classify_mixed_file_with_parsed_name(
    root: &Path,
    path: &Path,
    cache: &mut MixedClassificationCache,
    retain_parsed_name: bool,
) -> MixedManifestClassification {
    let Some(file_name) = path.file_name().and_then(|value| value.to_str()) else {
        return MixedManifestClassification::Unresolved;
    };
    if let Some(parsed_name) = parse_episode_filename(file_name) {
        return MixedManifestClassification::Episode(retain_parsed_name.then_some(parsed_name));
    }
    let series_nfo = path
        .strip_prefix(root)
        .ok()
        .and_then(|relative| relative.components().next())
        .map(|first| root.join(first.as_os_str()).join("tvshow.nfo"));
    if let Some(series_nfo) = series_nfo
        && cached_nfo_root_is(cache, &series_nfo, "tvshow").await
    {
        return MixedManifestClassification::Unresolved;
    }
    let movie_nfo = if let Some(candidate) =
        path.parent().map(|directory| directory.join("movie.nfo"))
        && cached_nfo_exists(cache, &candidate).await
    {
        Some(candidate)
    } else {
        let candidate = path.with_extension("nfo");
        cached_nfo_exists(cache, &candidate)
            .await
            .then_some(candidate)
    };
    if let Some(movie_nfo) = movie_nfo
        && cached_nfo_root_is(cache, &movie_nfo, "movie").await
    {
        let parsed_name = retain_parsed_name
            .then(|| parse_movie_filename(file_name))
            .flatten();
        return MixedManifestClassification::Movie(parsed_name);
    }
    let parsed_name = parse_movie_filename(file_name);
    if parsed_name
        .as_ref()
        .is_some_and(|parsed| parsed.production_year.is_some())
    {
        MixedManifestClassification::Movie(retain_parsed_name.then_some(parsed_name).flatten())
    } else {
        MixedManifestClassification::Unresolved
    }
}

pub(super) async fn cached_nfo_exists(cache: &mut MixedClassificationCache, path: &Path) -> bool {
    if let Some(exists) = cache.nfo_exists.get(path) {
        return *exists;
    }
    let exists = fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file());
    if cache.nfo_exists.len() >= MAX_MIXED_CLASSIFICATION_CACHE_ENTRIES {
        cache.nfo_exists.clear();
    }
    cache.nfo_exists.insert(path.to_owned(), exists);
    exists
}

pub(super) async fn cached_nfo_root_is(
    cache: &mut MixedClassificationCache,
    path: &Path,
    expected: &str,
) -> bool {
    let key = (path.to_owned(), expected.to_owned());
    if let Some(is_expected) = cache.nfo_roots.get(&key) {
        return *is_expected;
    }
    let is_expected = nfo_root_is(path, expected).await;
    if cache.nfo_roots.len() >= MAX_MIXED_CLASSIFICATION_CACHE_ENTRIES {
        cache.nfo_roots.clear();
    }
    cache.nfo_roots.insert(key, is_expected);
    is_expected
}

pub(super) async fn nfo_root_is(path: &Path, expected: &str) -> bool {
    let Ok(file) = fs::File::open(path).await else {
        return false;
    };
    let mut bytes = Vec::with_capacity(usize::try_from(MAX_NFO_ROOT_PROBE_BYTES).unwrap_or(4_096));
    if file
        .take(MAX_NFO_ROOT_PROBE_BYTES)
        .read_to_end(&mut bytes)
        .await
        .is_err()
    {
        return false;
    }
    nfo_root_prefix_is(&bytes, expected)
}

fn nfo_root_prefix_is(bytes: &[u8], expected: &str) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start_matches('\u{FEFF}');
    let mut reader = Reader::from_reader(trimmed.as_bytes());
    let mut buffer = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => {
                return event
                    .name()
                    .as_ref()
                    .eq_ignore_ascii_case(expected.as_bytes());
            }
            Ok(Event::Eof) | Err(_) => return false,
            Ok(_) => buffer.clear(),
        }
    }
}

pub fn parse_movie_filename(filename: &str) -> Option<ParsedMovieFilename> {
    parse_media_name(filename, MediaKind::Movie).map(|parsed| ParsedMovieFilename {
        title: parsed.title,
        sort_title: parsed.sort_title,
        production_year: parsed.production_year,
        edition_name: parsed.edition_name,
        quality_label: parsed.quality_label,
        provider_ids: parsed.provider_ids,
    })
}

pub(super) fn parse_movie_filename_with_variant_suffix(
    filename: &str,
    suffix: &str,
) -> Option<ParsedMovieFilename> {
    parse_media_name_with_variant_suffix(filename, MediaKind::Movie, Some(suffix)).map(|parsed| {
        ParsedMovieFilename {
            title: parsed.title,
            sort_title: parsed.sort_title,
            production_year: parsed.production_year,
            edition_name: parsed.edition_name,
            quality_label: parsed.quality_label,
            provider_ids: parsed.provider_ids,
        }
    })
}

pub(super) fn movie_provider_ids(
    path: &Path,
    file_provider_ids: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    merge_movie_provider_ids(file_provider_ids.clone(), &movie_folder_provider_ids(path))
}

pub(super) fn merge_movie_provider_ids(
    mut file_provider_ids: BTreeMap<String, String>,
    folder_provider_ids: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    for (provider, provider_id) in folder_provider_ids {
        file_provider_ids
            .entry(provider.clone())
            .or_insert_with(|| provider_id.clone());
    }
    file_provider_ids
}

pub(super) fn movie_folder_provider_ids_for_directory(
    directory: &Path,
) -> BTreeMap<String, String> {
    let Some(folder_name) = directory.file_name().and_then(|name| name.to_str()) else {
        return BTreeMap::new();
    };
    parse_media_name(folder_name, MediaKind::Movie)
        .map(|folder| folder.provider_ids)
        .unwrap_or_default()
}

pub(super) fn movie_folder_provider_ids(path: &Path) -> BTreeMap<String, String> {
    let Some(directory) = path.parent() else {
        return BTreeMap::new();
    };
    movie_folder_provider_ids_for_directory(directory)
}

pub(super) fn provider_ids_json(provider_ids: &BTreeMap<String, String>) -> Option<String> {
    (!provider_ids.is_empty())
        .then(|| serde_json::to_string(provider_ids).unwrap_or_else(|_| "{}".to_owned()))
}

pub fn parse_episode_filename(filename: &str) -> Option<ParsedEpisodeFilename> {
    let parsed = parse_media_name(filename, MediaKind::Episode)?;
    let season = parsed.season?;
    let episode = parsed.episode?;
    let title = if parsed.title.is_empty() {
        format!("Episode {episode:02}")
    } else {
        parsed.title
    };
    Some(ParsedEpisodeFilename {
        title,
        sort_title: parsed.sort_title,
        production_year: parsed.production_year,
        season,
        episode,
        absolute_number: parsed.absolute_number,
        edition_name: parsed.edition_name,
        quality_label: parsed.quality_label,
        provider_ids: parsed.provider_ids,
    })
}

pub(super) fn clean_hierarchy_title(value: &str) -> String {
    clean_title(value)
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct EpisodeHierarchy {
    pub(super) series_path: String,
    pub(super) series_title: String,
    pub(super) production_year: Option<i32>,
    pub(super) provider_ids: BTreeMap<String, String>,
    pub(super) season_number: u32,
    /// Version label taken from a `Season N <label>` directory, if any.
    pub(super) season_label: Option<String>,
}

pub(super) fn episode_hierarchy(
    relative_path: &str,
    parsed: &ParsedEpisodeFilename,
) -> EpisodeHierarchy {
    let components = relative_path
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>();
    let directories = components
        .split_last()
        .map(|(_, directories)| directories)
        .unwrap_or(&[]);
    let season_directory_index = directories
        .iter()
        .rposition(|value| parse_season_directory_name(value).is_some());
    let series_components = season_directory_index
        .map(|index| &directories[..index])
        .unwrap_or(directories);
    let series_path = if series_components.is_empty() {
        "Series".to_owned()
    } else {
        series_components.join("/")
    };
    let parsed_series = series_components
        .last()
        .and_then(|value| parse_media_name(value, MediaKind::Series));
    let series_title = parsed_series
        .as_ref()
        .map(|value| value.title.clone())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Series".to_owned());
    let production_year = parsed_series
        .as_ref()
        .and_then(|value| value.production_year)
        .or(parsed.production_year);
    let provider_ids = parsed_series
        .map(|value| value.provider_ids.clone())
        .filter(|provider_ids| !provider_ids.is_empty())
        .unwrap_or_else(|| parsed.provider_ids.clone());
    let season_directory = directories
        .iter()
        .rev()
        .find_map(|value| parse_season_directory(value));
    let season_number = season_directory
        .as_ref()
        .map_or(parsed.season, |(season, _)| *season);
    let season_label = season_directory.and_then(|(_, label)| label);
    EpisodeHierarchy {
        series_path,
        series_title,
        production_year,
        provider_ids,
        season_number,
        season_label,
    }
}

impl EpisodeHierarchy {
    /// Edition name stored on the media source: the filename's own edition wins,
    /// otherwise the season directory label. It is deliberately not part of the
    /// episode identity so differently labelled directories merge into one episode.
    pub(super) fn source_edition_name(&self, parsed: &ParsedEpisodeFilename) -> Option<String> {
        parsed
            .edition_name
            .clone()
            .or_else(|| self.season_label.clone())
    }
}

pub(super) fn legacy_series_identity(
    root: &StoredLibraryRoot,
    hierarchy: &EpisodeHierarchy,
) -> Option<String> {
    hierarchy
        .series_path
        .split('/')
        .next()
        .filter(|component| !component.is_empty())
        .map(|component| format!("series:{}:{component}", root.id))
}

pub(super) fn parse_season_directory_name(value: &str) -> Option<u32> {
    parse_season_directory(value).map(|(season, _)| season)
}

/// Parses a season directory name into its season number and optional version label.
///
/// Accepts `Season N`, `SN`, `Specials`, the legacy `Season N (digits)` form, and
/// `Season N <label>` or `Season N - <label>` (also `Season N-<label>`) where
/// `<label>` is one whitespace-free, non-numeric word (for example `DV`, `HDR`,
/// `CMCTV`, or `国语`). Directories sharing a season number belong to the same
/// season; the label only names the media version.
pub(crate) fn parse_season_directory(value: &str) -> Option<(u32, Option<String>)> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("specials") {
        return Some((0, None));
    }
    let lowered = trimmed.to_ascii_lowercase();
    let prefix_len = if lowered.starts_with("season") {
        "season".len()
    } else if lowered.starts_with('s') {
        1
    } else {
        return None;
    };
    let rest = trimmed[prefix_len..].trim_start();
    let digits_len = rest
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(rest.len());
    let season = rest[..digits_len].parse::<u32>().ok()?;
    let remainder = &rest[digits_len..];
    if remainder.is_empty() {
        return Some((season, None));
    }
    // A duplicated folder is named `Season 1 (1)` by most tools but `Season 1(1)` by some, so the
    // copy marker is recognised with or without the separating space. A version label such as
    // `Season 1DV` still stays rejected: only a parenthesised number is a copy marker.
    let trimmed_remainder = remainder.trim();
    if let Some(inner) = trimmed_remainder
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
        && !inner.is_empty()
        && inner.chars().all(|character| character.is_ascii_digit())
    {
        return Some((season, None));
    }
    if !remainder.starts_with(char::is_whitespace) && !remainder.starts_with('-') {
        return None;
    }
    let label = if let Some(after_dash) = trimmed_remainder.strip_prefix('-') {
        let label = after_dash.trim();
        // Reject season ranges like `Season 1-2` / `Season 1 - 2` and bare punctuation like `-`.
        if label.chars().all(|character| character.is_ascii_digit()) {
            return None;
        }
        label
    } else {
        trimmed_remainder
    };
    if label.is_empty()
        || label.contains(char::is_whitespace)
        || !label.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    Some((season, Some(label.to_owned())))
}

/// Well-known media extra/bonus subfolder names (Emby/Jellyfin/Plex conventions) that are not
/// indexed as standalone movies or TV series.
const IGNORED_EXTRA_DIRECTORY_NAMES: &[&str] = &[
    "extras",
    "featurettes",
    "trailers",
    "behind the scenes",
    "deleted scenes",
    "interviews",
    "scenes",
    "shorts",
    "sample",
    "samples",
];

fn is_ignored_extra_directory_component(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lowered = trimmed.to_ascii_lowercase();
    IGNORED_EXTRA_DIRECTORY_NAMES.contains(&lowered.as_str())
}

/// Returns `true` when `relative_dir` traverses a nested extra/bonus subfolder in a library kind
/// where extras should not be indexed as movies or series.
///
/// `HOMEVIDEOS` libraries keep every directory, and top-level library folders (for example
/// `<root>/Extras/...`) are never ignored so a real show or movie named `Extras` stays visible.
/// Exact name matching also preserves year/provider-tagged folders such as `Extras (2005)`.
pub(in crate::application::scanner) fn is_ignored_extra_relative_directory(
    library_kind: &str,
    relative_dir: &str,
) -> bool {
    if library_kind == "HOMEVIDEOS" {
        return false;
    }
    let mut components = relative_dir
        .split(['/', '\\'])
        .filter(|component| !component.is_empty());
    let Some(_first) = components.next() else {
        return false;
    };
    components.any(is_ignored_extra_directory_component)
}

/// Returns `true` when `relative_path` lies inside a nested extra/bonus subfolder that should be
/// skipped (and cleaned up if previously indexed) for `library_kind`.
pub(in crate::application::scanner) fn is_ignored_extra_relative_file(
    library_kind: &str,
    relative_path: &str,
) -> bool {
    if library_kind == "HOMEVIDEOS" {
        return false;
    }
    let Some((parent_dir, _file_name)) = relative_path.rsplit_once(['/', '\\']) else {
        return false;
    };
    is_ignored_extra_relative_directory(library_kind, parent_dir)
}

pub(super) fn trailing_hyphen_variant_candidates(filename: &str) -> Option<Vec<(&str, &str)>> {
    let stem = Path::new(filename).file_stem()?.to_str()?;
    if has_multi_part_marker(filename) || has_source_variant_marker(filename) {
        return None;
    }
    let candidates = stem
        .match_indices('-')
        .filter_map(|(index, _)| {
            let base = &stem[..index];
            let suffix = &stem[index + 1..];
            (!base.is_empty()
                && !suffix.is_empty()
                && suffix.trim() == suffix
                && suffix.chars().any(char::is_alphanumeric)
                && suffix.chars().all(|character| {
                    character.is_alphanumeric()
                        || matches!(character, '-' | '_' | '.' | ' ' | '\'' | '’')
                }))
            .then_some((base, suffix))
        })
        .collect::<Vec<_>>();
    (!candidates.is_empty()).then_some(candidates)
}

pub(super) async fn infer_sibling_movie_variant_suffix(path: &Path) -> Option<String> {
    infer_sibling_movie_variant_suffix_with_probe(path, |sibling| async move {
        fs::symlink_metadata(sibling)
            .await
            .is_ok_and(|metadata| metadata.file_type().is_file())
    })
    .await
}

pub(in crate::application::scanner) fn infer_sibling_movie_variant_suffix_from_file_names(
    path: &Path,
    sibling_regular_files: &HashSet<OsString>,
) -> Option<String> {
    let filename = path.file_name()?.to_str()?;
    let candidates = trailing_hyphen_variant_candidates(filename)?;
    let _directory = path.parent()?;
    let extensions = movie_variant_extensions(path);
    let mut matched_suffixes = HashSet::new();
    let mut sibling_name = String::new();
    for (base, suffix) in candidates.iter().rev() {
        for extension in &extensions {
            sibling_name.clear();
            sibling_name.push_str(base);
            sibling_name.push('.');
            sibling_name.push_str(extension);
            if sibling_regular_files.contains(OsStr::new(&sibling_name)) {
                matched_suffixes.insert(*suffix);
                break;
            }
        }
        if matched_suffixes.len() > 1 {
            return None;
        }
    }
    if matched_suffixes.len() == 1 {
        matched_suffixes.into_iter().next().map(str::to_owned)
    } else {
        None
    }
}

/// Builds an in-memory regular movie file-name set from a complete single-batch manifest
/// directory observation.
///
/// Returns `None` when the batch contains any file symlink (since link deduplication can drop
/// a shadowed regular file from the observation list) or when no movie entry in the directory
/// has trailing-hyphen variant candidates (avoiding any allocation for ordinary folders).
pub(in crate::application::scanner) fn manifest_entries_regular_movie_files(
    entries: &[NewScanManifestEntry],
) -> Option<Arc<HashSet<OsString>>> {
    let has_file_symlink = entries
        .iter()
        .any(|entry| entry.entry_kind == "FILE" && entry.is_symlink);
    if has_file_symlink {
        return None;
    }
    let has_hyphen_movie = entries.iter().any(|entry| {
        entry.entry_kind == "FILE"
            && is_supported_movie_file(Path::new(&entry.relative_path))
            && Path::new(&entry.relative_path)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| trailing_hyphen_variant_candidates(name).is_some())
    });
    if !has_hyphen_movie {
        return None;
    }
    let files = entries
        .iter()
        .filter(|entry| {
            entry.entry_kind == "FILE"
                && !entry.is_symlink
                && is_supported_movie_file(Path::new(&entry.relative_path))
        })
        .filter_map(|entry| {
            Path::new(&entry.relative_path)
                .file_name()
                .map(OsStr::to_os_string)
        })
        .collect::<HashSet<_>>();
    Some(Arc::new(files))
}

async fn read_directory_regular_file_names(directory: &Path) -> HashSet<OsString> {
    let directory = if directory.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        directory.to_owned()
    };
    tokio::task::spawn_blocking(move || {
        let mut files = HashSet::new();
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return files;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|file_type| file_type.is_file()) {
                files.insert(entry.file_name());
            }
        }
        files
    })
    .await
    .unwrap_or_default()
}

/// Per-parent-directory cache of regular (non-symlink) file names for O(1) sibling movie variant
/// suffix inference.
///
/// Uses a `OnceCell` per directory so concurrent tasks processing files in the same folder share
/// a single `read_dir` pass instead of issuing `22 × H` sequential `symlink_metadata` syscalls
/// per hyphenated movie file.
type RegularFilesCell = Arc<tokio::sync::OnceCell<Arc<HashSet<OsString>>>>;
type DirectoryRegularFilesMap = HashMap<PathBuf, RegularFilesCell>;

#[derive(Clone, Default)]
pub(in crate::application::scanner) struct DirectoryRegularFilesCache {
    entries: Arc<tokio::sync::Mutex<DirectoryRegularFilesMap>>,
}

impl DirectoryRegularFilesCache {
    pub(in crate::application::scanner) async fn insert_directory_regular_files(
        &self,
        directory: PathBuf,
        files: HashSet<OsString>,
    ) {
        let cell = {
            let mut entries = self.entries.lock().await;
            Arc::clone(
                entries
                    .entry(directory)
                    .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
            )
        };
        let _ = cell.set(Arc::new(files));
    }

    pub(in crate::application::scanner) async fn regular_files_for(
        &self,
        directory: &Path,
    ) -> Arc<HashSet<OsString>> {
        let cell = {
            let mut entries = self.entries.lock().await;
            Arc::clone(
                entries
                    .entry(directory.to_owned())
                    .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
            )
        };
        Arc::clone(
            cell.get_or_init(|| async {
                Arc::new(read_directory_regular_file_names(directory).await)
            })
            .await,
        )
    }

    pub(in crate::application::scanner) async fn infer_sibling_movie_variant_suffix(
        &self,
        path: &Path,
    ) -> Option<String> {
        let filename = path.file_name()?.to_str()?;
        trailing_hyphen_variant_candidates(filename)?;
        let directory = path.parent()?;
        let regular_files = self.regular_files_for(directory).await;
        infer_sibling_movie_variant_suffix_from_file_names(path, &regular_files)
    }

    #[cfg(test)]
    async fn cached_directory_count(&self) -> usize {
        self.entries.lock().await.len()
    }
}

#[derive(Clone)]
pub(in crate::application::scanner) enum MovieVariantSiblingLookup {
    FileNames(Arc<HashSet<OsString>>),
    DirectoryCache(DirectoryRegularFilesCache),
}

impl MovieVariantSiblingLookup {
    pub(in crate::application::scanner) async fn infer_suffix(
        &self,
        path: &Path,
    ) -> Option<String> {
        match self {
            Self::FileNames(files) => {
                infer_sibling_movie_variant_suffix_from_file_names(path, files)
            }
            Self::DirectoryCache(cache) => cache.infer_sibling_movie_variant_suffix(path).await,
        }
    }
}

pub(super) async fn infer_sibling_movie_variant_suffix_with_probe<F, Fut>(
    path: &Path,
    mut is_regular_file: F,
) -> Option<String>
where
    F: FnMut(PathBuf) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let filename = path.file_name()?.to_str()?;
    let candidates = trailing_hyphen_variant_candidates(filename)?;
    let directory = path.parent()?;
    let extensions = movie_variant_extensions(path);
    let mut matched_suffixes = HashSet::new();
    for (base, suffix) in candidates.iter().rev() {
        for extension in &extensions {
            let sibling = directory.join(format!("{base}.{extension}"));
            if is_regular_file(sibling).await {
                matched_suffixes.insert(*suffix);
                break;
            }
        }
        if matched_suffixes.len() > 1 {
            return None;
        }
    }
    if matched_suffixes.len() == 1 {
        matched_suffixes.into_iter().next().map(str::to_owned)
    } else {
        None
    }
}

pub(super) fn movie_variant_extensions(path: &Path) -> Vec<String> {
    let mut extensions = Vec::with_capacity(1 + 2 * super::SUPPORTED_MOVIE_EXTENSIONS.len());
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        extensions.push(extension.to_owned());
    }
    for extension in super::SUPPORTED_MOVIE_EXTENSIONS {
        for candidate in [extension.to_owned(), extension.to_ascii_uppercase()] {
            if !extensions.contains(&candidate) {
                extensions.push(candidate);
            }
        }
    }
    extensions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sibling_variant_file_name_lookup_matches_filesystem_probe_semantics()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let movie_dir = temp_dir.path().join("Movies");
        tokio::fs::create_dir_all(&movie_dir).await?;

        let solo_hyphen = movie_dir.join("Spider-Man (2002).mkv");
        let base_upper = movie_dir.join("ADN-610.MKV");
        let variant = movie_dir.join("ADN-610-Alternate-Cut.mp4");
        let ambiguous_base = movie_dir.join("DUP.mkv");
        let ambiguous_mid = movie_dir.join("DUP-100.mp4");
        let ambiguous_variant = movie_dir.join("DUP-100-Director.mp4");
        let tagged = movie_dir.join("ADN-610-C [tmdbid=123].mp4");
        let no_hyphen = movie_dir.join("Inception (2010).mkv");

        for path in [
            &solo_hyphen,
            &base_upper,
            &variant,
            &ambiguous_base,
            &ambiguous_mid,
            &ambiguous_variant,
            &tagged,
            &no_hyphen,
        ] {
            tokio::fs::write(path, b"video").await?;
        }

        // A symlink with a matching base name must NOT count as a regular sibling file.
        #[cfg(unix)]
        let symlink_variant = {
            let link_target = temp_dir.path().join("target.mp4");
            tokio::fs::write(&link_target, b"target").await?;
            std::os::unix::fs::symlink(&link_target, movie_dir.join("LINK-100.mp4"))?;
            let path = movie_dir.join("LINK-100-C.mp4");
            tokio::fs::write(&path, b"variant").await?;
            path
        };

        let cache = DirectoryRegularFilesCache::default();
        // A filename without hyphen candidates must not even read its parent directory.
        assert_eq!(
            cache.infer_sibling_movie_variant_suffix(&no_hyphen).await,
            None
        );
        assert_eq!(cache.cached_directory_count().await, 0);

        let files = cache.regular_files_for(&movie_dir).await;
        assert_eq!(cache.cached_directory_count().await, 1);

        let mut cases: Vec<(&Path, Option<&str>)> = vec![
            (&solo_hyphen, None),
            (&variant, Some("Alternate-Cut")),
            (&ambiguous_variant, None),
            (&tagged, None),
            (&no_hyphen, None),
        ];
        #[cfg(unix)]
        cases.push((&symlink_variant, None));

        for (path, expected) in cases {
            let from_probe = infer_sibling_movie_variant_suffix(path).await;
            let from_names = infer_sibling_movie_variant_suffix_from_file_names(path, &files);
            let from_cache = cache.infer_sibling_movie_variant_suffix(path).await;
            assert_eq!(
                from_probe.as_deref(),
                expected,
                "probe for {}",
                path.display()
            );
            assert_eq!(from_names, from_probe, "file names for {}", path.display());
            assert_eq!(from_cache, from_probe, "cache for {}", path.display());
        }
        assert_eq!(cache.cached_directory_count().await, 1);
        Ok(())
    }

    #[test]
    fn manifest_entries_regular_movie_files_skips_symlinks_and_non_hyphen_dirs() {
        let make_entry =
            |relative_path: &str, entry_kind: &str, is_symlink: bool| NewScanManifestEntry {
                relative_path: relative_path.to_owned(),
                entry_kind: entry_kind.to_owned(),
                size: 1,
                modified_at: 1,
                device: Some(1),
                inode: Some(1),
                fingerprint: vec![1],
                fingerprint_pending: false,
                is_symlink,
                resolved_path: None,
            };

        let plain = vec![
            make_entry("Movies/Inception (2010).mkv", "FILE", false),
            make_entry("Movies/Inception (2010).nfo", "FILE", false),
        ];
        assert!(manifest_entries_regular_movie_files(&plain).is_none());

        let with_symlink = vec![
            make_entry("Movies/ADN-610-C.mp4", "FILE", false),
            make_entry("Movies/ADN-610.mp4", "FILE", true),
        ];
        assert!(manifest_entries_regular_movie_files(&with_symlink).is_none());

        let with_variant = vec![
            make_entry("Movies/ADN-610.MKV", "FILE", false),
            make_entry("Movies/ADN-610-C.mp4", "FILE", false),
            make_entry("Movies/ADN-610.nfo", "FILE", false),
            make_entry("Movies/Subdir", "DIRECTORY", false),
        ];
        let files = manifest_entries_regular_movie_files(&with_variant)
            .expect("hyphenated regular movie files should build set");
        assert!(files.contains(OsStr::new("ADN-610.MKV")));
        assert!(files.contains(OsStr::new("ADN-610-C.mp4")));
        assert!(!files.contains(OsStr::new("ADN-610.nfo")));
        assert!(!files.contains(OsStr::new("Subdir")));
        assert_eq!(
            infer_sibling_movie_variant_suffix_from_file_names(
                Path::new("/root/Movies/ADN-610-C.mp4"),
                &files,
            )
            .as_deref(),
            Some("C")
        );
    }

    #[tokio::test]
    async fn nfo_root_is_reads_bounded_prefix_with_bom_comments_and_truncated_utf8()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;

        // Large file (> 4 KiB) with UTF-8 BOM, XML declaration, comment, and a multi-byte UTF-8
        // character straddling byte 4,096 followed by malformed trailing bytes well past 4 KiB.
        let header = "\u{FEFF}  \n<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- header -->\n<TVShow><plot>";
        let mut large_tvshow = header.as_bytes().to_vec();
        // Pad so a 3-byte Chinese character ('中' = E4 B8 AD) crosses byte 4,096.
        while large_tvshow.len() < 4_094 {
            large_tvshow.push(b'a');
        }
        large_tvshow.extend_from_slice("中文中文".as_bytes());
        large_tvshow.extend_from_slice(&vec![b'x'; 64 * 1024]);
        let tvshow_nfo = temp_dir.path().join("tvshow.nfo");
        tokio::fs::write(&tvshow_nfo, &large_tvshow).await?;

        assert!(nfo_root_is(&tvshow_nfo, "tvshow").await);
        assert!(!nfo_root_is(&tvshow_nfo, "movie").await);

        // Self-closing tag with UTF-8 BOM and leading whitespace.
        let movie_nfo = temp_dir.path().join("movie.nfo");
        tokio::fs::write(&movie_nfo, "\u{FEFF}\r\n  <!-- ok -->\n<movie/>").await?;
        assert!(nfo_root_is(&movie_nfo, "movie").await);

        // Unterminated comment exceeding 4 KiB must return false without reading past 4 KiB.
        let mut huge_comment = b"<!-- ".to_vec();
        huge_comment.extend_from_slice(&vec![b'z'; 5_000]);
        huge_comment.extend_from_slice(b" --><movie />");
        let bounded_nfo = temp_dir.path().join("bounded.nfo");
        tokio::fs::write(&bounded_nfo, &huge_comment).await?;
        assert!(!nfo_root_is(&bounded_nfo, "movie").await);

        // Missing file returns false cleanly.
        assert!(!nfo_root_is(&temp_dir.path().join("missing.nfo"), "movie").await);
        Ok(())
    }

    #[tokio::test]
    async fn directory_regular_files_cache_insert_prepopulates_without_reading_disk() {
        let cache = DirectoryRegularFilesCache::default();
        let virtual_dir = PathBuf::from("/nonexistent-virtual-dir-for-cache-test");
        let files = HashSet::from([
            OsString::from("ADN-610.mkv"),
            OsString::from("ADN-610-C.mp4"),
        ]);
        cache
            .insert_directory_regular_files(virtual_dir.clone(), files)
            .await;

        assert_eq!(cache.cached_directory_count().await, 1);
        assert_eq!(
            cache
                .infer_sibling_movie_variant_suffix(&virtual_dir.join("ADN-610-C.mp4"))
                .await
                .as_deref(),
            Some("C")
        );
    }
}
