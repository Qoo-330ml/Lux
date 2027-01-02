use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt,
    io::Cursor,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::UNIX_EPOCH,
};

use quick_xml::{
    Decoder, Writer,
    escape::{escape, unescape},
    events::{BytesEnd, BytesStart, BytesText, Event},
    reader::Reader,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::{
    fs,
    sync::{Mutex, OnceCell, OwnedMutexGuard},
};
use uuid::Uuid;

use crate::application::metadata::{
    MetadataField, MetadataSource, MetadataState, NfoError, NfoMetadata, find_nfo_path,
    nfo_fingerprint, nfo_fingerprint_from_stamp, parse_nfo, series_directory,
};
use crate::application::metadata_paths::{library_item_directory_at_root, metadata_root};
use crate::application::metadata_writeback::{
    MetadataWriteTarget, item_metadata_write_target,
    resolve_metadata_write_target_with_library_json,
};
use crate::application::people::{ActorCredit, PersonIdentity};
use crate::application::probe::{MediaProbeResult, MediaStreamResult, StreamType};
use crate::storage::{
    Database, MediaMetadataUpdate, StorageError, StoredMediaItemKind, StoredMediaSourcePath,
    StoredMediaWritebackContext,
};

static NFO_TARGET_WRITE_LOCKS: std::sync::LazyLock<
    crate::application::keyed_lock::KeyedAsyncLocks<PathBuf>,
> = std::sync::LazyLock::new(crate::application::keyed_lock::KeyedAsyncLocks::new);

async fn acquire_nfo_target_write_lock(target: &Path) -> OwnedMutexGuard<()> {
    NFO_TARGET_WRITE_LOCKS.acquire(target).await
}

mod ratings;

pub use ratings::{NfoRatingEntry, RatingsNfoPatch, RatingsWriteOutcome};

#[derive(Clone, Default)]
pub(crate) struct LocalNfoProjectionCache {
    entries: Arc<Mutex<HashMap<PathBuf, Arc<OnceCell<CachedNfoProjectionResult>>>>>,
}

type CachedNfoProjectionResult = Result<Option<LocalNfoProjection>, CachedNfoProjectionError>;

#[derive(Clone)]
enum CachedNfoProjectionError {
    Io {
        path: PathBuf,
        kind: std::io::ErrorKind,
        message: String,
    },
    Parse(CachedNfoParseError),
    Other(String),
}

#[derive(Clone)]
enum CachedNfoParseError {
    TooLarge,
    TooManyEvents,
    FieldTooLarge,
    DocTypeNotAllowed,
    Unbalanced,
    Xml(String),
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
}

impl CachedNfoProjectionError {
    fn from_write_error(error: NfoWriteError) -> Self {
        match error {
            NfoWriteError::Io { path, source } => Self::Io {
                path,
                kind: source.kind(),
                message: source.to_string(),
            },
            NfoWriteError::Nfo(error) => Self::Parse(match error {
                NfoError::TooLarge => CachedNfoParseError::TooLarge,
                NfoError::TooManyEvents => CachedNfoParseError::TooManyEvents,
                NfoError::FieldTooLarge => CachedNfoParseError::FieldTooLarge,
                NfoError::DocTypeNotAllowed => CachedNfoParseError::DocTypeNotAllowed,
                NfoError::Unbalanced => CachedNfoParseError::Unbalanced,
                NfoError::Xml(message) => CachedNfoParseError::Xml(message),
                NfoError::Io(source) => CachedNfoParseError::Io {
                    kind: source.kind(),
                    message: source.to_string(),
                },
            }),
            other => Self::Other(other.to_string()),
        }
    }

    fn into_write_error(self) -> NfoWriteError {
        match self {
            Self::Io {
                path,
                kind,
                message,
            } => NfoWriteError::Io {
                path,
                source: std::io::Error::new(kind, message),
            },
            Self::Parse(error) => NfoWriteError::Nfo(match error {
                CachedNfoParseError::TooLarge => NfoError::TooLarge,
                CachedNfoParseError::TooManyEvents => NfoError::TooManyEvents,
                CachedNfoParseError::FieldTooLarge => NfoError::FieldTooLarge,
                CachedNfoParseError::DocTypeNotAllowed => NfoError::DocTypeNotAllowed,
                CachedNfoParseError::Unbalanced => NfoError::Unbalanced,
                CachedNfoParseError::Xml(message) => NfoError::Xml(message),
                CachedNfoParseError::Io { kind, message } => {
                    NfoError::Io(std::io::Error::new(kind, message))
                }
            }),
            Self::Other(message) => NfoWriteError::InvalidMetadata(message),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LocalNfoCredit {
    pub provider_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct LocalNfoDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub votes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tagline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premiered: Option<String>,
    #[serde(rename = "releaseDate", skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aired: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_air_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certification: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub countries: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub studios: Vec<String>,
    /// Item-level `<tag>` values, kept separate from `genres` so the parental-control projection
    /// (`media_content_restriction_tags`) keeps matching on genres only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_ids: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub directors: Vec<LocalNfoCredit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub writers: Vec<LocalNfoCredit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trailers: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalNfoProjection {
    pub metadata: NfoMetadata,
    pub details: LocalNfoDetails,
    pub actors: Vec<ActorCredit>,
}

/// Compatibility alias for callers that used the original movie-only name.
pub type MovieNfoCredit = LocalNfoCredit;
/// Compatibility alias for callers that used the original movie-only name.
pub type MovieNfoDetails = LocalNfoDetails;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MovieNfoMetadata {
    pub base: NfoMetadata,
    pub rating: Option<f64>,
    pub votes: Option<i64>,
    pub tagline: Option<String>,
    pub premiered: Option<String>,
    pub releasedate: Option<String>,
    pub last_air_date: Option<String>,
    pub runtime: Option<i32>,
    pub status: Option<String>,
    pub original_language: Option<String>,
    pub website: Option<String>,
    pub set_name: Option<String>,
    pub set_id: Option<String>,
    pub poster_url: Option<String>,
    pub fanart_url: Option<String>,
    pub certification: Option<String>,
    pub countries: Vec<String>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub provider_ids: BTreeMap<String, String>,
    pub directors: Vec<MovieNfoCredit>,
    pub writers: Vec<MovieNfoCredit>,
    pub actors: Vec<ActorCredit>,
    pub trailers: Vec<String>,
}

pub(crate) const MAX_LOCAL_NFO_BYTES: usize = 1024 * 1024;
const MAX_LOCAL_NFO_EVENTS: usize = 20_000;
const LOCAL_NFO_CACHE_SCHEMA_VERSION: u8 = 2;
const MAX_MOVIE_NFO_ACTORS: usize = 100;
const MAX_MOVIE_NFO_STREAMS: usize = 128;
const MAX_MOVIE_ACTOR_FIELD_BYTES: usize = 256 * 1024;
const MAX_MOVIE_NFO_DETAILS_ITEMS: usize = 64;
const MAX_MOVIE_NFO_DETAILS_TEXT_BYTES: usize = 256 * 1024;
const MAX_MOVIE_NFO_DETAILS_URL_BYTES: usize = 2048;
const MAX_MOVIE_NFO_DETAILS_ID_BYTES: usize = 256;
const MAX_NFO_RATING_ENTRIES: usize = 64;

/// Parses all local NFO projections in one bounded XML pass.
///
/// Background enrichment uses this entry point so base metadata, rich detail
/// fields, and actor relations always come from the same source revision.
pub fn parse_local_nfo_projection(bytes: &[u8]) -> Result<LocalNfoProjection, NfoError> {
    parse_local_nfo_projection_inner(bytes, false).map(|(projection, _)| projection)
}

fn normalize_nfo_match_text(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn actor_identity_priority(provider: &str) -> u8 {
    match provider {
        "tmdb" => 0,
        "douban" => 1,
        "imdb" => 2,
        _ => 3,
    }
}

fn select_primary_actor_identity(identities: &[PersonIdentity]) -> Option<&PersonIdentity> {
    identities.iter().min_by(|left, right| {
        actor_identity_priority(&left.provider)
            .cmp(&actor_identity_priority(&right.provider))
            .then_with(|| left.provider.cmp(&right.provider))
            .then_with(|| left.id.cmp(&right.id))
    })
}

fn push_unique_actor_identity(identities: &mut Vec<PersonIdentity>, provider: &str, id: &str) {
    let provider = provider.trim().to_ascii_lowercase();
    let id = id.trim();
    if provider.is_empty() || id.is_empty() {
        return;
    }
    if !identities
        .iter()
        .any(|existing| existing.provider == provider && existing.id == id)
    {
        identities.push(PersonIdentity {
            provider,
            id: id.to_owned(),
        });
    }
}

fn collect_actor_identities(actor: &ActorCredit) -> Vec<PersonIdentity> {
    let mut identities = Vec::new();
    for identity in &actor.identities {
        push_unique_actor_identity(&mut identities, &identity.provider, &identity.id);
    }
    if !actor.id.trim().is_empty() {
        let provider = actor.provider.as_deref().unwrap_or("tmdb");
        push_unique_actor_identity(&mut identities, provider, &actor.id);
    }
    identities.sort_by(|left, right| {
        left.provider
            .cmp(&right.provider)
            .then_with(|| left.id.cmp(&right.id))
    });
    identities
}

fn normalized_provider_ids(details: &LocalNfoDetails) -> BTreeMap<String, String> {
    let mut ids = BTreeMap::new();
    for (provider, value) in &details.provider_ids {
        let key = provider.trim().to_ascii_lowercase();
        let value = value.trim();
        if !key.is_empty() && !value.is_empty() {
            ids.entry(key).or_insert_with(|| value.to_owned());
        }
    }
    ids
}

fn nfo_projections_describe_same_movie(
    primary: &LocalNfoProjection,
    fallback: &LocalNfoProjection,
) -> bool {
    let primary_ids = normalized_provider_ids(&primary.details);
    let fallback_ids = normalized_provider_ids(&fallback.details);
    let mut shared_provider_id = false;
    for (provider, primary_value) in &primary_ids {
        if let Some(fallback_value) = fallback_ids.get(provider) {
            if !primary_value.eq_ignore_ascii_case(fallback_value) {
                return false;
            }
            shared_provider_id = true;
        }
    }
    if let (Some(left_year), Some(right_year)) = (
        primary.metadata.production_year,
        fallback.metadata.production_year,
    ) && left_year != right_year
    {
        return false;
    }
    if shared_provider_id {
        return true;
    }
    let primary_titles = [
        primary.metadata.title.as_deref(),
        primary.metadata.original_title.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(normalize_nfo_match_text)
    .filter(|title| !title.is_empty())
    .collect::<Vec<_>>();
    let fallback_titles = [
        fallback.metadata.title.as_deref(),
        fallback.metadata.original_title.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(normalize_nfo_match_text)
    .filter(|title| !title.is_empty())
    .collect::<Vec<_>>();
    primary_titles
        .iter()
        .any(|title| fallback_titles.contains(title))
}

fn find_matching_fallback_actor<'a>(
    primary: &ActorCredit,
    fallback_actors: &'a [ActorCredit],
) -> Option<&'a ActorCredit> {
    let name = normalize_nfo_match_text(&primary.name);
    if name.is_empty() {
        return None;
    }
    let candidates = fallback_actors
        .iter()
        .filter(|candidate| normalize_nfo_match_text(&candidate.name) == name)
        .collect::<Vec<_>>();
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }
    if candidates.is_empty() {
        return None;
    }
    if let Some(character) = primary
        .character
        .as_deref()
        .map(normalize_nfo_match_text)
        .filter(|value| !value.is_empty())
    {
        let role_matches = candidates
            .iter()
            .copied()
            .filter(|candidate| {
                candidate
                    .character
                    .as_deref()
                    .map(normalize_nfo_match_text)
                    .as_deref()
                    == Some(character.as_str())
            })
            .collect::<Vec<_>>();
        if role_matches.len() == 1 {
            return role_matches.into_iter().next();
        }
    }
    if let Some(order) = primary.order {
        let order_matches = candidates
            .into_iter()
            .filter(|candidate| candidate.order == Some(order))
            .collect::<Vec<_>>();
        if order_matches.len() == 1 {
            return order_matches.into_iter().next();
        }
    }
    None
}

/// Complementarily merges `fallback` (`movie.nfo`) into `primary` (`<video>.nfo`) when both
/// describe the same film, supplementing missing item provider IDs and actor identities without
/// overriding `<video>.nfo` or mixing a conflicting `movie.nfo`.
pub fn merge_complementary_movie_nfo_projections(
    primary: &mut LocalNfoProjection,
    fallback: &LocalNfoProjection,
) -> bool {
    if !nfo_projections_describe_same_movie(primary, fallback) {
        return false;
    }
    for (provider, value) in &fallback.details.provider_ids {
        let key = provider.trim();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            continue;
        }
        let already_present = primary
            .details
            .provider_ids
            .keys()
            .any(|existing| existing.eq_ignore_ascii_case(key));
        if !already_present {
            primary
                .details
                .provider_ids
                .insert(key.to_owned(), value.to_owned());
        }
    }
    if primary.actors.is_empty() {
        if !fallback.actors.is_empty() {
            primary.actors = fallback.actors.clone();
        }
        return true;
    }
    for actor in &mut primary.actors {
        let Some(fallback_actor) = find_matching_fallback_actor(actor, &fallback.actors) else {
            continue;
        };
        let mut merged_identities = collect_actor_identities(actor);
        for identity in collect_actor_identities(fallback_actor) {
            push_unique_actor_identity(&mut merged_identities, &identity.provider, &identity.id);
        }
        merged_identities.sort_by(|left, right| {
            left.provider
                .cmp(&right.provider)
                .then_with(|| left.id.cmp(&right.id))
        });
        if let Some(primary_identity) = select_primary_actor_identity(&merged_identities) {
            let primary_missing = actor.id.trim().is_empty();
            let upgrades_priority = actor.provider.as_deref().is_some_and(|existing| {
                actor_identity_priority(&primary_identity.provider)
                    < actor_identity_priority(&existing.to_ascii_lowercase())
            });
            if primary_missing || upgrades_priority {
                actor.id = primary_identity.id.clone();
                actor.provider = Some(primary_identity.provider.clone());
            }
        }
        actor.identities = merged_identities;
        if actor.character.is_none() {
            actor.character = fallback_actor.character.clone();
        }
        if actor.order.is_none() {
            actor.order = fallback_actor.order;
        }
    }
    true
}

pub(crate) fn parse_local_nfo_projection_with_semantic_fingerprint(
    bytes: &[u8],
) -> Result<(LocalNfoProjection, Vec<u8>), NfoError> {
    parse_local_nfo_projection_inner(bytes, true)
}

fn parse_local_nfo_projection_inner(
    bytes: &[u8],
    include_semantic_fingerprint: bool,
) -> Result<(LocalNfoProjection, Vec<u8>), NfoError> {
    if bytes.len() > MAX_LOCAL_NFO_BYTES {
        return Err(NfoError::TooLarge);
    }

    let mut reader = Reader::from_reader(Cursor::new(bytes));
    // Preserve intra-element spaces adjacent to entity references (for example
    // `"Tom " + &amp; + " Jerry"`) in both modes; each field trims its
    // accumulated text when closing the element.
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut projection = LocalNfoProjection::default();
    let mut active_direct = None;
    let mut actor_depth = None;
    let mut active_actor = None;
    let mut current_actor = None;
    let mut depth = 0_usize;
    let mut event_count = 0_usize;
    let mut in_text_run = false;
    let mut semantic_tokens = include_semantic_fingerprint.then(Vec::new);
    let mut ratings_depth = None;
    let mut rating_entries: Vec<ParsedRatingEntry> = Vec::new();
    let mut active_rating_entry = None;
    let mut active_rating_field: Option<ActiveRatingField> = None;

    loop {
        // Count a contiguous run of text and predefined/character entity references as one text
        // event. Total input and decoded field sizes remain bounded by `MAX_LOCAL_NFO_BYTES` and
        // `MAX_MOVIE_NFO_DETAILS_TEXT_BYTES`, while structural XML floods still hit
        // `MAX_LOCAL_NFO_EVENTS`.
        let event = reader.read_event_into(&mut buffer);
        let counts_toward_limit = match &event {
            Ok(Event::Text(_) | Event::GeneralRef(_)) => {
                let first_in_run = !in_text_run;
                in_text_run = true;
                first_in_run
            }
            _ => {
                in_text_run = false;
                true
            }
        };
        if counts_toward_limit {
            event_count = event_count.saturating_add(1);
            if event_count > MAX_LOCAL_NFO_EVENTS {
                return Err(NfoError::TooManyEvents);
            }
        }
        match event {
            Ok(Event::Eof) => {
                if depth != 0 {
                    return Err(NfoError::Unbalanced);
                }
                break;
            }
            Ok(Event::Start(event)) => {
                if let Some(tokens) = semantic_tokens.as_mut() {
                    tokens.push(NfoSemanticToken::start(&event, reader.decoder())?);
                }
                depth = depth.saturating_add(1);
                if depth == 2 && event.name().as_ref() == b"actor" {
                    actor_depth = Some(depth);
                    current_actor = Some(ParsedMovieActor::default());
                    active_direct = None;
                } else if actor_depth == Some(depth.saturating_sub(1)) {
                    active_actor =
                        movie_actor_field(event.name().as_ref()).map(|field| ActiveActorValue {
                            field,
                            text: String::new(),
                        });
                } else if depth == 2 {
                    active_direct = direct_value_kind(&event)?;
                    if event.name().as_ref() == b"ratings" {
                        ratings_depth = Some(depth);
                        rating_entries.clear();
                        active_rating_entry = None;
                        active_rating_field = None;
                    }
                } else if let Some(rating_depth) = ratings_depth {
                    if depth == rating_depth.saturating_add(1) && event.name().as_ref() == b"rating"
                    {
                        active_rating_entry = if rating_entries.len() < MAX_NFO_RATING_ENTRIES {
                            Some(rating_entry(&event)?)
                        } else {
                            None
                        };
                    } else if depth == rating_depth.saturating_add(2) {
                        active_rating_field = match event.name().as_ref() {
                            b"value" => Some(ActiveRatingField {
                                field: RatingFieldKind::Value,
                                text: String::new(),
                            }),
                            b"votes" => Some(ActiveRatingField {
                                field: RatingFieldKind::Votes,
                                text: String::new(),
                            }),
                            _ => None,
                        };
                    }
                }
            }
            Ok(Event::Text(event)) => {
                let decoded = event
                    .decode()
                    .map_err(|error| NfoError::Xml(error.to_string()))?;
                let value =
                    unescape(decoded.as_ref()).map_err(|error| NfoError::Xml(error.to_string()))?;
                if let Some(tokens) = semantic_tokens.as_mut() {
                    let content = event
                        .xml10_content()
                        .map_err(|error| NfoError::Xml(error.to_string()))?;
                    let semantic_value = unescape(content.as_ref())
                        .map_err(|error| NfoError::Xml(error.to_string()))?;
                    if depth != 0 || !is_xml_whitespace(&semantic_value) {
                        push_nfo_semantic_text(tokens, semantic_value.as_ref());
                    }
                }
                append_projection_text(
                    depth,
                    actor_depth,
                    ratings_depth,
                    active_direct.as_mut(),
                    active_actor.as_mut(),
                    active_rating_field.as_mut(),
                    value.as_ref(),
                )?;
            }
            Ok(Event::CData(event)) => {
                let value = event
                    .decode()
                    .map_err(|error| NfoError::Xml(error.to_string()))?;
                if let Some(tokens) = semantic_tokens.as_mut() {
                    let content = event
                        .xml10_content()
                        .map_err(|error| NfoError::Xml(error.to_string()))?;
                    push_nfo_semantic_text(tokens, content.as_ref());
                }
                append_projection_text(
                    depth,
                    actor_depth,
                    ratings_depth,
                    active_direct.as_mut(),
                    active_actor.as_mut(),
                    active_rating_field.as_mut(),
                    value.as_ref(),
                )?;
            }
            Ok(Event::End(event)) => {
                if let Some(tokens) = semantic_tokens.as_mut() {
                    let name = reader
                        .decoder()
                        .decode(event.name().as_ref())
                        .map_err(|error| NfoError::Xml(error.to_string()))?
                        .into_owned()
                        .into_bytes();
                    tokens.push(NfoSemanticToken::End(name));
                }
                if actor_depth == Some(depth) && event.name().as_ref() == b"actor" {
                    if let Some(actor) = current_actor.take() {
                        push_parsed_actor(&mut projection.actors, actor);
                    }
                    actor_depth = None;
                    active_actor = None;
                } else if actor_depth == Some(depth.saturating_sub(1)) {
                    if let (Some(actor), Some(active)) =
                        (current_actor.as_mut(), active_actor.take())
                    {
                        assign_movie_actor_field(
                            actor,
                            active.field,
                            active.text.trim().to_owned(),
                        )?;
                    }
                } else if depth == 2
                    && let Some(active) = active_direct.take()
                {
                    let raw_value = active.text.trim().to_owned();
                    assign_direct_value(&mut projection, active, &raw_value)?;
                } else if let Some(rating_depth) = ratings_depth {
                    if depth == rating_depth.saturating_add(2) {
                        if let (Some(entry), Some(field)) =
                            (active_rating_entry.as_mut(), active_rating_field.take())
                        {
                            let text = field.text.trim().to_owned();
                            if !text.is_empty() {
                                match field.field {
                                    RatingFieldKind::Value => entry.value = Some(text),
                                    RatingFieldKind::Votes => entry.votes = Some(text),
                                }
                            }
                        }
                    } else if depth == rating_depth.saturating_add(1) {
                        if let Some(entry) = active_rating_entry.take() {
                            rating_entries.push(entry);
                        }
                        active_rating_field = None;
                    } else if depth == rating_depth {
                        ratings_depth = None;
                        active_rating_entry = None;
                        active_rating_field = None;
                    }
                }
                if depth == 0 {
                    return Err(NfoError::Unbalanced);
                }
                depth -= 1;
            }
            Ok(Event::Empty(event)) => {
                if event.name().as_ref() == b"ratings" && ratings_depth == Some(2) {
                    ratings_depth = None;
                    active_rating_entry = None;
                    active_rating_field = None;
                }
                if let Some(tokens) = semantic_tokens.as_mut() {
                    let decoder = reader.decoder();
                    tokens.push(NfoSemanticToken::start(&event, decoder)?);
                    let name = decoder
                        .decode(event.name().as_ref())
                        .map_err(|error| NfoError::Xml(error.to_string()))?
                        .into_owned()
                        .into_bytes();
                    tokens.push(NfoSemanticToken::End(name));
                }
            }
            Ok(Event::PI(event)) => {
                if let Some(tokens) = semantic_tokens.as_mut() {
                    let decoder = reader.decoder();
                    let target = decoder
                        .decode(event.target())
                        .map_err(|error| NfoError::Xml(error.to_string()))?
                        .into_owned()
                        .into_bytes();
                    let content = decoder
                        .decode(event.content())
                        .map_err(|error| NfoError::Xml(error.to_string()))?;
                    let content = normalize_xml_10_line_endings(content.as_ref()).into_bytes();
                    tokens.push(NfoSemanticToken::ProcessingInstruction { target, content });
                }
            }
            Ok(Event::DocType(_)) => return Err(NfoError::DocTypeNotAllowed),
            Ok(Event::GeneralRef(event)) => {
                let value = match event
                    .resolve_char_ref()
                    .map_err(|error| NfoError::Xml(error.to_string()))?
                {
                    Some(character) => character.to_string(),
                    None => {
                        let name = event
                            .decode()
                            .map_err(|error| NfoError::Xml(error.to_string()))?;
                        match name.as_ref() {
                            "amp" => "&".to_owned(),
                            "lt" => "<".to_owned(),
                            "gt" => ">".to_owned(),
                            "apos" => "'".to_owned(),
                            "quot" => "\"".to_owned(),
                            _ => {
                                return Err(NfoError::Xml(format!(
                                    "undeclared entity reference: &{name};"
                                )));
                            }
                        }
                    }
                };
                if let Some(tokens) = semantic_tokens.as_mut() {
                    push_nfo_semantic_text(tokens, &value);
                }
                append_projection_text(
                    depth,
                    actor_depth,
                    ratings_depth,
                    active_direct.as_mut(),
                    active_actor.as_mut(),
                    active_rating_field.as_mut(),
                    &value,
                )?;
            }
            Ok(_) => {}
            Err(error) => return Err(NfoError::Xml(error.to_string())),
        }
        buffer.clear();
    }

    // A flat `<rating>`/`<votes>` pair remains the primary source; the Emby/Kodi
    // `<ratings>` container only fills in when the flat form is absent, so the two
    // shapes never mix a rating from one provider with votes from another.
    if projection.details.rating.is_none()
        && let Some((rating, votes)) = select_container_rating(&rating_entries)
    {
        projection.details.rating = Some(rating);
        if projection.details.votes.is_none() {
            projection.details.votes = votes;
        }
    }

    let semantic_fingerprint = semantic_tokens
        .as_deref()
        .map(nfo_semantic_fingerprint_from_tokens)
        .unwrap_or_default();
    Ok((projection, semantic_fingerprint))
}

#[derive(Clone, Debug)]
enum NfoSemanticToken {
    Start {
        name: Vec<u8>,
        attributes: Vec<(Vec<u8>, String)>,
        preserve_whitespace: Option<bool>,
    },
    End(Vec<u8>),
    Text(String),
    ProcessingInstruction {
        target: Vec<u8>,
        content: Vec<u8>,
    },
}

impl NfoSemanticToken {
    fn start(event: &BytesStart<'_>, decoder: Decoder) -> Result<Self, NfoError> {
        let mut attributes = event
            .attributes()
            .with_checks(true)
            .map(|attribute| {
                let attribute = attribute.map_err(|error| NfoError::Xml(error.to_string()))?;
                // XML 1.0 normalizes literal attribute whitespace before
                // resolving references. Doing this after unescaping would
                // incorrectly equate a literal newline (normalized to a
                // space) with `&#xA;` (which remains a newline).
                let raw_value = decoder
                    .decode(&attribute.value)
                    .map_err(|error| NfoError::Xml(error.to_string()))?;
                let normalized_value = normalize_xml_attribute_whitespace(raw_value.as_ref());
                let value = unescape(&normalized_value)
                    .map_err(|error| NfoError::Xml(error.to_string()))?
                    .into_owned();
                let name = decoder
                    .decode(attribute.key.as_ref())
                    .map_err(|error| NfoError::Xml(error.to_string()))?
                    .into_owned()
                    .into_bytes();
                Ok((name, value))
            })
            .collect::<Result<Vec<_>, NfoError>>()?;
        attributes.sort_by(|left, right| left.0.cmp(&right.0));
        let preserve_whitespace = attributes
            .iter()
            .find(|(name, _)| name.as_slice() == b"xml:space")
            .and_then(|(_, value)| match value.as_str() {
                "preserve" => Some(true),
                "default" => Some(false),
                _ => None,
            });
        let name = decoder
            .decode(event.name().as_ref())
            .map_err(|error| NfoError::Xml(error.to_string()))?
            .into_owned()
            .into_bytes();
        Ok(Self::Start {
            name,
            attributes,
            preserve_whitespace,
        })
    }
}

fn normalize_xml_attribute_whitespace(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                if characters.peek() == Some(&'\n') {
                    characters.next();
                }
                normalized.push(' ');
            }
            '\n' | '\t' => normalized.push(' '),
            character => normalized.push(character),
        }
    }
    normalized
}

fn normalize_xml_10_line_endings(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\r' {
            if characters.peek() == Some(&'\n') {
                characters.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(character);
        }
    }
    normalized
}

fn push_nfo_semantic_text(tokens: &mut Vec<NfoSemanticToken>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(NfoSemanticToken::Text(previous)) = tokens.last_mut() {
        previous.push_str(text);
    } else {
        tokens.push(NfoSemanticToken::Text(text.to_owned()));
    }
}

#[derive(Default)]
struct NfoSemanticElementState {
    token_index: usize,
    has_child_element: bool,
    has_non_whitespace_text: bool,
    preserve_whitespace: bool,
}

fn nfo_semantic_fingerprint_from_tokens(tokens: &[NfoSemanticToken]) -> Vec<u8> {
    let mut element_only_whitespace = vec![false; tokens.len()];
    let mut stack = Vec::<NfoSemanticElementState>::new();
    let mut inherited_preserve_whitespace = Vec::<bool>::new();
    for (token_index, token) in tokens.iter().enumerate() {
        match token {
            NfoSemanticToken::Start {
                preserve_whitespace,
                ..
            } => {
                if let Some(parent) = stack.last_mut() {
                    parent.has_child_element = true;
                }
                let inherited = inherited_preserve_whitespace
                    .last()
                    .copied()
                    .unwrap_or(false);
                let preserve_whitespace = preserve_whitespace.unwrap_or(inherited);
                stack.push(NfoSemanticElementState {
                    token_index,
                    preserve_whitespace,
                    ..NfoSemanticElementState::default()
                });
                inherited_preserve_whitespace.push(preserve_whitespace);
            }
            NfoSemanticToken::Text(text) => {
                if let Some(element) = stack.last_mut() {
                    element.has_non_whitespace_text |= !is_xml_whitespace(text);
                }
            }
            NfoSemanticToken::ProcessingInstruction { .. } => {}
            NfoSemanticToken::End(_) => {
                if let Some(element) = stack.pop() {
                    inherited_preserve_whitespace.pop();
                    element_only_whitespace[element.token_index] = element.has_child_element
                        && !element.has_non_whitespace_text
                        && !element.preserve_whitespace;
                }
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(b"LUX-NFO-SEMANTIC-2\0");
    let mut skip_whitespace_stack = Vec::<bool>::new();
    for (token_index, token) in tokens.iter().enumerate() {
        match token {
            NfoSemanticToken::Start {
                name, attributes, ..
            } => {
                hasher.update(*b"S");
                hash_nfo_semantic_bytes(&mut hasher, name);
                hasher.update((attributes.len() as u64).to_be_bytes());
                for (name, value) in attributes {
                    hash_nfo_semantic_bytes(&mut hasher, name);
                    hash_nfo_semantic_bytes(&mut hasher, value.as_bytes());
                }
                skip_whitespace_stack.push(element_only_whitespace[token_index]);
            }
            NfoSemanticToken::End(name) => {
                hasher.update(*b"E");
                hash_nfo_semantic_bytes(&mut hasher, name);
                skip_whitespace_stack.pop();
            }
            NfoSemanticToken::Text(text) => {
                if skip_whitespace_stack.last().copied().unwrap_or(false) && is_xml_whitespace(text)
                {
                    continue;
                }
                hasher.update(*b"T");
                hash_nfo_semantic_bytes(&mut hasher, text.as_bytes());
            }
            NfoSemanticToken::ProcessingInstruction { target, content } => {
                hasher.update(*b"P");
                hash_nfo_semantic_bytes(&mut hasher, target);
                hash_nfo_semantic_bytes(&mut hasher, content);
            }
        }
    }
    hasher.finalize().to_vec()
}

fn hash_nfo_semantic_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn is_xml_whitespace(value: &str) -> bool {
    value.chars().all(is_xml_whitespace_character)
}

fn is_xml_whitespace_character(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\r' | '\n')
}

/// Reads the direct `<actor>` nodes used by Emby/Kodi local NFO files.
///
/// This intentionally only extracts the actor fields needed by the people
/// cache. The caller can run it during background metadata enrichment without
/// asking the detail endpoint to parse an untrusted XML document.
pub fn parse_local_nfo_actors(bytes: &[u8]) -> Result<Vec<ActorCredit>, NfoError> {
    parse_local_nfo_projection(bytes).map(|projection| projection.actors)
}

/// Compatibility wrapper for the original movie-only parser name.
pub fn parse_movie_nfo_actors(bytes: &[u8]) -> Result<Vec<ActorCredit>, NfoError> {
    parse_local_nfo_actors(bytes)
}

#[derive(Default)]
struct ParsedMovieActor {
    name: Option<String>,
    role: Option<String>,
    identities: Vec<PersonIdentity>,
    order: Option<i32>,
}

#[derive(Clone, Copy)]
enum MovieActorField {
    Name,
    Role,
    TmdbId,
    ImdbId,
    DoubanId,
    Order,
}

fn movie_actor_field(tag: &[u8]) -> Option<MovieActorField> {
    match tag {
        b"name" => Some(MovieActorField::Name),
        b"role" | b"character" => Some(MovieActorField::Role),
        b"tmdbid" => Some(MovieActorField::TmdbId),
        b"imdbid" => Some(MovieActorField::ImdbId),
        b"doubanid" => Some(MovieActorField::DoubanId),
        b"order" => Some(MovieActorField::Order),
        _ => None,
    }
}

fn assign_movie_actor_field(
    actor: &mut ParsedMovieActor,
    field: MovieActorField,
    value: String,
) -> Result<(), NfoError> {
    if value.len() > MAX_MOVIE_ACTOR_FIELD_BYTES {
        return Err(NfoError::FieldTooLarge);
    }
    if value.is_empty() {
        return Ok(());
    }
    match field {
        MovieActorField::Name => actor.name = Some(value),
        MovieActorField::Role => actor.role = Some(value),
        MovieActorField::TmdbId => {
            push_unique_actor_identity(&mut actor.identities, "tmdb", &value)
        }
        MovieActorField::ImdbId => {
            push_unique_actor_identity(&mut actor.identities, "imdb", &value)
        }
        MovieActorField::DoubanId => {
            push_unique_actor_identity(&mut actor.identities, "douban", &value)
        }
        MovieActorField::Order => actor.order = value.parse::<i32>().ok(),
    }
    Ok(())
}

/// Reads rich direct-child fields shared by movie, series, season and episode NFO files.
///
/// This is deliberately a background-only parser. The detail endpoint reads
/// the JSON snapshot produced from this value instead of opening an NFO file.
pub fn parse_local_nfo_details(bytes: &[u8]) -> Result<LocalNfoDetails, NfoError> {
    parse_local_nfo_projection(bytes).map(|projection| projection.details)
}

/// Compatibility wrapper for the original movie-only parser name.
pub fn parse_movie_nfo_details(bytes: &[u8]) -> Result<LocalNfoDetails, NfoError> {
    parse_local_nfo_details(bytes)
}

struct ActiveDirectValue {
    base: Option<BaseNfoField>,
    rich: Option<RichValueKind>,
    text: String,
}

struct ActiveActorValue {
    field: MovieActorField,
    text: String,
}

/// One `<rating>` entry inside an Emby/Jellyfin/Kodi `<ratings>` container.
#[derive(Default)]
struct ParsedRatingEntry {
    provider: Option<String>,
    is_default: bool,
    max: Option<f64>,
    value: Option<String>,
    votes: Option<String>,
}

/// The nested `<value>` or `<votes>` element of the rating entry being read.
struct ActiveRatingField {
    field: RatingFieldKind,
    text: String,
}

#[derive(Clone, Copy)]
enum RatingFieldKind {
    Value,
    Votes,
}

#[derive(Clone, Copy)]
enum BaseNfoField {
    Title,
    OriginalTitle,
    Year,
    Overview,
}

fn direct_value_kind(event: &BytesStart<'_>) -> Result<Option<ActiveDirectValue>, NfoError> {
    let base = base_nfo_field(event.name().as_ref());
    let rich = rich_value_kind(event)?;
    if base.is_none() && rich.is_none() {
        return Ok(None);
    }
    Ok(Some(ActiveDirectValue {
        base,
        rich,
        text: String::new(),
    }))
}

fn base_nfo_field(name: &[u8]) -> Option<BaseNfoField> {
    match name {
        b"title" => Some(BaseNfoField::Title),
        b"originaltitle" | b"original_title" => Some(BaseNfoField::OriginalTitle),
        b"year" => Some(BaseNfoField::Year),
        b"plot" | b"overview" => Some(BaseNfoField::Overview),
        _ => None,
    }
}

fn append_projection_text(
    depth: usize,
    actor_depth: Option<usize>,
    ratings_depth: Option<usize>,
    direct: Option<&mut ActiveDirectValue>,
    actor: Option<&mut ActiveActorValue>,
    rating_field: Option<&mut ActiveRatingField>,
    value: &str,
) -> Result<(), NfoError> {
    if depth == 2 {
        if let Some(direct) = direct {
            append_rich_text(&mut direct.text, value)?;
        }
    } else if let (Some(ratings_depth), Some(field)) = (ratings_depth, rating_field)
        && depth == ratings_depth.saturating_add(2)
    {
        append_rich_text(&mut field.text, value)?;
    } else if actor_depth.is_some_and(|actor_depth| depth == actor_depth.saturating_add(1))
        && let Some(actor) = actor
    {
        append_rich_text(&mut actor.text, value)?;
    }
    Ok(())
}

fn assign_direct_value(
    projection: &mut LocalNfoProjection,
    active: ActiveDirectValue,
    raw_value: &str,
) -> Result<(), NfoError> {
    if let Some(base) = active.base {
        assign_base_value(&mut projection.metadata, base, raw_value)?;
    }
    if let Some(rich) = active.rich {
        assign_rich_value(&mut projection.details, rich, raw_value)?;
    }
    Ok(())
}

fn assign_base_value(
    metadata: &mut NfoMetadata,
    field: BaseNfoField,
    raw_value: &str,
) -> Result<(), NfoError> {
    let value = raw_value.trim();
    if value.is_empty() {
        return Ok(());
    }
    if value.len() > MAX_MOVIE_NFO_DETAILS_TEXT_BYTES {
        return Err(NfoError::FieldTooLarge);
    }
    match field {
        BaseNfoField::Title => metadata.title = Some(value.to_owned()),
        BaseNfoField::OriginalTitle => metadata.original_title = Some(value.to_owned()),
        BaseNfoField::Year => {
            metadata.production_year = value
                .parse::<i32>()
                .ok()
                .filter(|year| (1800..=2200).contains(year));
        }
        BaseNfoField::Overview => metadata.overview = Some(value.to_owned()),
    }
    Ok(())
}

fn push_parsed_actor(actors: &mut Vec<ActorCredit>, mut actor: ParsedMovieActor) {
    let Some(name) = actor.name.map(|value| value.trim().to_owned()) else {
        return;
    };
    if name.is_empty() || actors.len() >= MAX_MOVIE_NFO_ACTORS {
        return;
    }
    actor.identities.sort_by(|left, right| {
        left.provider
            .cmp(&right.provider)
            .then_with(|| left.id.cmp(&right.id))
    });
    let primary = select_primary_actor_identity(&actor.identities);
    let id = primary
        .map(|identity| identity.id.clone())
        .unwrap_or_default();
    let provider = primary.map(|identity| identity.provider.clone());
    actors.push(ActorCredit {
        provider,
        identities: actor.identities,
        id,
        name,
        character: actor.role,
        order: actor.order,
        profile_url: None,
        person: None,
    });
}

enum RichValueKind {
    Rating,
    Votes,
    Tagline,
    Premiered,
    ReleaseDate,
    Aired,
    LastAirDate,
    Runtime,
    Status,
    OriginalLanguage,
    Website,
    SetName,
    SetId,
    Certification,
    Country,
    Genre,
    Studio,
    Tag,
    Provider(String),
    Director(String),
    Writer(String),
    SeasonNumber,
    EpisodeNumber,
    Trailer,
}

fn rich_value_kind(event: &BytesStart<'_>) -> Result<Option<RichValueKind>, NfoError> {
    let event_name = event.name();
    let tag = event_name.as_ref();
    let kind = match tag {
        b"rating" => RichValueKind::Rating,
        b"votes" => RichValueKind::Votes,
        b"tagline" => RichValueKind::Tagline,
        b"premiered" => RichValueKind::Premiered,
        b"releasedate" => RichValueKind::ReleaseDate,
        b"aired" | b"airdate" => RichValueKind::Aired,
        b"lastaired" | b"lastairdate" | b"ended" | b"enddate" => RichValueKind::LastAirDate,
        b"runtime" => RichValueKind::Runtime,
        b"status" => RichValueKind::Status,
        b"language" => RichValueKind::OriginalLanguage,
        b"website" => RichValueKind::Website,
        b"set" => RichValueKind::SetName,
        b"setid" => RichValueKind::SetId,
        b"mpaa" => RichValueKind::Certification,
        b"country" => RichValueKind::Country,
        b"genre" => RichValueKind::Genre,
        b"studio" => RichValueKind::Studio,
        b"tag" => RichValueKind::Tag,
        b"trailer" => RichValueKind::Trailer,
        b"director" => {
            RichValueKind::Director(attribute_value(event, b"tmdbid")?.unwrap_or_default())
        }
        b"writer" | b"credits" => {
            RichValueKind::Writer(attribute_value(event, b"tmdbid")?.unwrap_or_default())
        }
        b"season" | b"seasonnumber" => RichValueKind::SeasonNumber,
        b"episode" | b"episodenumber" => RichValueKind::EpisodeNumber,
        b"tmdbid" => RichValueKind::Provider("tmdb".to_owned()),
        b"imdbid" => RichValueKind::Provider("imdb".to_owned()),
        b"tvdbid" => RichValueKind::Provider("tvdb".to_owned()),
        b"wikidataid" => RichValueKind::Provider("wikidata".to_owned()),
        b"uniqueid" => {
            let Some(provider) = attribute_value(event, b"type")? else {
                return Ok(None);
            };
            let provider = provider.trim().to_ascii_lowercase();
            if !matches!(provider.as_str(), "tmdb" | "imdb" | "tvdb" | "wikidata") {
                return Ok(None);
            }
            RichValueKind::Provider(provider)
        }
        _ => return Ok(None),
    };
    Ok(Some(kind))
}

fn attribute_value(event: &BytesStart<'_>, name: &[u8]) -> Result<Option<String>, NfoError> {
    for attribute in event.attributes().with_checks(false) {
        let attribute = attribute.map_err(|error| NfoError::Xml(error.to_string()))?;
        if attribute.key.as_ref() == name {
            return attribute
                .unescape_value()
                .map(|value| Some(value.into_owned()))
                .map_err(|error| NfoError::Xml(error.to_string()));
        }
    }
    Ok(None)
}

/// Reads one `<rating>` entry of an Emby/Jellyfin/Kodi `<ratings>` container.
///
/// The container form nests the score and vote count
/// (`<rating name="tmdb" max="10"><value>7.6</value><votes>204</votes></rating>`),
/// so the flat `<rating>`/`<votes>` handling above does not reach them.
/// `default="true"` marks the entry the writer considers authoritative.
fn rating_entry(event: &BytesStart<'_>) -> Result<ParsedRatingEntry, NfoError> {
    let provider = attribute_value(event, b"name")?
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty() && value.len() <= MAX_MOVIE_NFO_DETAILS_ID_BYTES);
    let is_default = attribute_value(event, b"default")?.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes"
        )
    });
    let max = attribute_value(event, b"max")?
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0);
    Ok(ParsedRatingEntry {
        provider,
        is_default,
        max,
        value: None,
        votes: None,
    })
}

/// Picks the entry the ratings container should contribute and normalizes it to 0-10.
///
/// Entries that cannot produce a score are skipped instead of shadowing a usable
/// sibling: an explicit default wins, then the movie database entry, then the first
/// readable score.
fn select_container_rating(entries: &[ParsedRatingEntry]) -> Option<(f64, Option<i64>)> {
    let mut best: Option<(&ParsedRatingEntry, f64, u8)> = None;
    for entry in entries {
        let Some(rating) = container_rating_value(entry) else {
            continue;
        };
        let priority = if entry.is_default {
            0
        } else if entry.provider.as_deref().is_some_and(is_tmdb_provider_name) {
            1
        } else {
            2
        };
        if best.is_none_or(|(_, _, current)| priority < current) {
            best = Some((entry, rating, priority));
        }
    }
    let (entry, rating, _) = best?;
    let votes = entry
        .votes
        .as_deref()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0);
    Some((rating, votes))
}

fn container_rating_value(entry: &ParsedRatingEntry) -> Option<f64> {
    let value = entry.value.as_deref()?.trim().parse::<f64>().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    // Containers may declare a different scale (for example `max="100"`); Lux stores 0-10.
    let scaled = match entry.max {
        Some(max) => (value * 10.0 / max * 100.0).round() / 100.0,
        None => value,
    };
    (scaled.is_finite() && (0.0..=10.0).contains(&scaled)).then_some(scaled)
}

fn is_tmdb_provider_name(name: &str) -> bool {
    matches!(name, "tmdb" | "themoviedb")
}

fn append_rich_text(target: &mut String, value: &str) -> Result<(), NfoError> {
    if target.len().saturating_add(value.len()) > MAX_MOVIE_NFO_DETAILS_TEXT_BYTES {
        return Err(NfoError::FieldTooLarge);
    }
    target.push_str(value);
    Ok(())
}

fn assign_rich_value(
    details: &mut LocalNfoDetails,
    kind: RichValueKind,
    raw_value: &str,
) -> Result<(), NfoError> {
    if raw_value.is_empty() {
        return Ok(());
    }
    match kind {
        RichValueKind::Rating => {
            details.rating = raw_value
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite() && (0.0..=10.0).contains(value));
        }
        RichValueKind::Votes => {
            details.votes = raw_value.parse::<i64>().ok().filter(|value| *value >= 0);
        }
        RichValueKind::Runtime => {
            details.runtime = raw_value
                .parse::<i32>()
                .ok()
                .filter(|value| (0..=10_000).contains(value));
        }
        RichValueKind::Website => details.website = http_url(raw_value),
        RichValueKind::Trailer => {
            if let Some(value) = http_url(raw_value) {
                push_unique(&mut details.trailers, value);
            }
        }
        RichValueKind::Premiered => details.premiered = bounded_text(raw_value),
        RichValueKind::ReleaseDate => details.release_date = bounded_text(raw_value),
        RichValueKind::Aired => details.aired = bounded_text(raw_value),
        RichValueKind::LastAirDate => details.last_air_date = bounded_text(raw_value),
        RichValueKind::Tagline => details.tagline = bounded_text(raw_value),
        RichValueKind::Status => details.status = bounded_text(raw_value),
        RichValueKind::OriginalLanguage => details.original_language = bounded_text(raw_value),
        RichValueKind::SetName => details.set_name = bounded_text(raw_value),
        RichValueKind::SetId => details.set_id = bounded_id(raw_value),
        RichValueKind::Certification => details.certification = bounded_text(raw_value),
        RichValueKind::Country => push_bounded(&mut details.countries, raw_value),
        RichValueKind::Genre => push_bounded(&mut details.genres, raw_value),
        RichValueKind::Studio => push_bounded(&mut details.studios, raw_value),
        RichValueKind::Tag => push_bounded(&mut details.tags, raw_value),
        RichValueKind::Provider(provider) => {
            if let Some(value) = bounded_id(raw_value) {
                details.provider_ids.insert(provider, value);
            }
        }
        RichValueKind::Director(provider_id) => {
            push_credit(&mut details.directors, provider_id, raw_value);
        }
        RichValueKind::Writer(provider_id) => {
            push_credit(&mut details.writers, provider_id, raw_value);
        }
        RichValueKind::SeasonNumber => {
            details.season_number = raw_value
                .parse::<i32>()
                .ok()
                .filter(|value| (0..=10_000).contains(value));
        }
        RichValueKind::EpisodeNumber => {
            details.episode_number = raw_value
                .parse::<i32>()
                .ok()
                .filter(|value| (0..=100_000).contains(value));
        }
    }
    Ok(())
}

fn bounded_text(value: &str) -> Option<String> {
    (value.len() <= MAX_MOVIE_NFO_DETAILS_TEXT_BYTES).then(|| value.to_owned())
}

fn bounded_id(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= MAX_MOVIE_NFO_DETAILS_ID_BYTES).then(|| value.to_owned())
}

fn http_url(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() <= MAX_MOVIE_NFO_DETAILS_URL_BYTES
        && (value.starts_with("https://") || value.starts_with("http://")))
    .then(|| value.to_owned())
}

fn push_bounded(values: &mut Vec<String>, value: &str) {
    if values.len() >= MAX_MOVIE_NFO_DETAILS_ITEMS {
        return;
    }
    let Some(value) = bounded_text(value) else {
        return;
    };
    push_unique(values, value);
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.iter().any(|existing| existing == &value)
        && values.len() < MAX_MOVIE_NFO_DETAILS_ITEMS
    {
        values.push(value);
    }
}

fn push_credit(values: &mut Vec<LocalNfoCredit>, provider_id: String, name: &str) {
    let Some(name) = bounded_text(name) else {
        return;
    };
    if values.len() >= MAX_MOVIE_NFO_DETAILS_ITEMS {
        return;
    }
    if values
        .iter()
        .any(|credit| credit.provider_id == provider_id && credit.name == name)
    {
        return;
    }
    values.push(LocalNfoCredit { provider_id, name });
}

/// Decoded details kept for repeat detail views.
///
/// The cached JSON row can be large (the stress fixture pads it to 131 KB), and the detail path used
/// to read and re-parse it on every request. Entries are keyed by the stored source fingerprint,
/// which is a cheap column to fetch, so a hit skips both the JSON read and the parse. A write
/// replaces the fingerprint and therefore invalidates the entry.
const NFO_DECODE_CACHE_CAPACITY: usize = 256;

/// Fingerprint, byte length and update time of the cached row: cheap to fetch, and all three change
/// when the row is rewritten or repaired, so a stale decode is detected without reading the JSON.
type NfoValidity = (Vec<u8>, i64, i64);

#[derive(Default)]
struct LocalNfoDecodeCache {
    entries: HashMap<String, CachedNfoDetails>,
    order: VecDeque<(String, u64)>,
    next_generation: u64,
}

struct CachedNfoDetails {
    validity: NfoValidity,
    details: Arc<LocalNfoDetails>,
    generation: u64,
}

impl LocalNfoDecodeCache {
    fn validity(&self, item_id: &str) -> Option<NfoValidity> {
        self.entries
            .get(item_id)
            .map(|entry| entry.validity.clone())
    }

    fn get(&mut self, item_id: &str, validity: &NfoValidity) -> Option<LocalNfoDetails> {
        let (details, generation) = {
            let entry = self.entries.get_mut(item_id)?;
            if &entry.validity != validity {
                return None;
            }
            self.next_generation = self.next_generation.wrapping_add(1);
            entry.generation = self.next_generation;
            (Arc::clone(&entry.details), entry.generation)
        };
        self.order.push_back((item_id.to_owned(), generation));
        self.compact_order_if_bloated();
        Some((*details).clone())
    }

    fn insert(&mut self, item_id: &str, validity: NfoValidity, details: LocalNfoDetails) {
        self.insert_arc(item_id, validity, Arc::new(details));
    }

    fn insert_arc(&mut self, item_id: &str, validity: NfoValidity, details: Arc<LocalNfoDetails>) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.entries.insert(
            item_id.to_owned(),
            CachedNfoDetails {
                validity,
                details,
                generation,
            },
        );
        self.order.push_back((item_id.to_owned(), generation));
        while self.entries.len() > NFO_DECODE_CACHE_CAPACITY {
            let Some((oldest_key, oldest_gen)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest_key)
                .is_some_and(|entry| entry.generation == oldest_gen)
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.compact_order_if_bloated();
    }

    fn forget(&mut self, item_id: &str) {
        self.entries.remove(item_id);
    }

    fn compact_order_if_bloated(&mut self) {
        if self.order.len() <= NFO_DECODE_CACHE_CAPACITY * 4 {
            return;
        }
        let entries = &self.entries;
        self.order.retain(|(key, generation)| {
            entries
                .get(key)
                .is_some_and(|entry| entry.generation == *generation)
        });
    }
}

mod store;
mod write_service;
pub use store::*;
#[allow(unused_imports)]
use store::*;
pub use write_service::*;
#[allow(unused_imports)]
use write_service::*;
#[cfg(test)]
mod nfo_tests;

#[cfg(test)]
mod projection_entity_tests {
    use super::parse_local_nfo_projection;

    #[test]
    fn parse_local_nfo_projection_preserves_xml_entities_and_adjacent_spaces() {
        let xml = br#"<movie>
            <title>  Tom &amp; Jerry  </title>
            <plot>It&apos;s &quot;good&quot; &lt;3 &amp; more &#39;quotes&#x27;</plot>
            <tagline>Rock &#x26; Roll</tagline>
            <actor>
                <name>D&apos;Angelo</name>
                <role>O&#39;Connor &amp; Co.</role>
            </actor>
        </movie>"#;

        let projection =
            parse_local_nfo_projection(xml).expect("NFO with entities must parse cleanly");
        assert_eq!(projection.metadata.title.as_deref(), Some("Tom & Jerry"));
        assert_eq!(
            projection.metadata.overview.as_deref(),
            Some("It's \"good\" <3 & more 'quotes'")
        );
        assert_eq!(projection.details.tagline.as_deref(), Some("Rock & Roll"));
        assert_eq!(projection.actors.len(), 1);
        assert_eq!(projection.actors[0].name, "D'Angelo");
        assert_eq!(
            projection.actors[0].character.as_deref(),
            Some("O'Connor & Co.")
        );
    }
}
