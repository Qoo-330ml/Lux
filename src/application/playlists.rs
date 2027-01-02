use std::collections::{HashMap, HashSet};

use crate::{
    application::{
        access::AccessPrincipal,
        catalog::{CatalogError, CatalogFilter, CatalogItem, CatalogService},
    },
    storage::{
        Database, GLOBAL_COLLECTION_LIBRARY_ID, NewPlaylist, PLAYLIST_MAX_ITEMS,
        PlaylistAppendResult, PlaylistMoveResult, PlaylistUpdate, StorageError, StoredPlaylist,
        StoredPlaylistEntry,
    },
};

pub const PLAYLIST_MAX_MUTATION_IDS: usize = 200;
const PLAYLIST_MAX_NAME_CHARS: usize = 256;
const PLAYLIST_MAX_OVERVIEW_CHARS: usize = 4_096;
const PLAYLIST_VISIBILITY_BATCH_SIZE: usize = 200;

#[derive(Clone)]
pub struct PlaylistService {
    database: Database,
    catalog: CatalogService,
}

#[derive(Debug)]
pub enum PlaylistError {
    InvalidName,
    InvalidOverview,
    InvalidMediaType,
    InvalidIndex,
    InvalidItemIds,
    Forbidden,
    NotFound,
    LimitExceeded,
    Storage(StorageError),
}

impl From<StorageError> for PlaylistError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<CatalogError> for PlaylistError {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => Self::NotFound,
            CatalogError::Storage(storage) => Self::Storage(storage),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CreatePlaylistInput {
    pub name: String,
    pub overview: Option<String>,
    pub media_type: Option<String>,
    pub is_public: bool,
    pub item_ids: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct UpdatePlaylistInput {
    pub name: Option<String>,
    pub overview: Option<Option<String>>,
    pub is_public: Option<bool>,
}

#[derive(Clone, Debug)]
pub(crate) struct PlaylistSummary {
    pub(crate) playlist: StoredPlaylist,
    pub(crate) visible_item_count: i64,
    pub(crate) cumulative_runtime_ticks: i64,
    pub(crate) first_visible_item_id: Option<String>,
    pub(crate) first_visible_poster_tag: Option<String>,
    pub(crate) can_write: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PlaylistSummaryPage {
    pub(crate) items: Vec<PlaylistSummary>,
    pub(crate) total: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct PlaylistEntryItem {
    pub(crate) entry_id: String,
    pub(crate) item: CatalogItem,
}

#[derive(Clone, Debug)]
pub(crate) struct PlaylistItemsPage {
    pub(crate) entries: Vec<PlaylistEntryItem>,
    pub(crate) total: i64,
}

impl PlaylistService {
    pub fn new(database: Database, catalog: CatalogService) -> Self {
        Self { database, catalog }
    }

    pub async fn count_visible_playlists(
        &self,
        principal: AccessPrincipal,
    ) -> Result<i64, PlaylistError> {
        Ok(self
            .database
            .count_visible_playlists(&principal.user_id_string(), principal.is_admin)
            .await?)
    }

    pub(crate) async fn list_visible_playlists(
        &self,
        principal: AccessPrincipal,
        offset: i64,
        limit: i64,
    ) -> Result<PlaylistSummaryPage, PlaylistError> {
        let user_id = principal.user_id_string();
        let (playlists, total) = self
            .database
            .list_visible_playlists_page(&user_id, principal.is_admin, offset, limit)
            .await?;
        let mut summaries = Vec::with_capacity(playlists.len());
        for playlist in playlists {
            summaries.push(self.build_summary(principal, playlist).await?);
        }
        Ok(PlaylistSummaryPage {
            items: summaries,
            total,
        })
    }

    pub(crate) async fn get_playlist_summary(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
    ) -> Result<Option<PlaylistSummary>, PlaylistError> {
        let Some(playlist) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Ok(None);
        };
        if !can_read_playlist(principal, &playlist) {
            return Ok(None);
        }
        Ok(Some(self.build_summary(principal, playlist).await?))
    }

    pub(crate) async fn list_playlist_items(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<PlaylistItemsPage, PlaylistError> {
        let Some(playlist) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Err(PlaylistError::NotFound);
        };
        if !can_read_playlist(principal, &playlist) {
            return Err(PlaylistError::NotFound);
        }
        let entries = self.database.list_playlist_entries(&playlist.id).await?;
        let visible_items = self.resolve_visible_items_map(principal, &entries).await?;
        let mut visible_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(item) = visible_items.get(&entry.media_item_id) {
                visible_entries.push(PlaylistEntryItem {
                    entry_id: entry.id,
                    item: item.clone(),
                });
            }
        }
        let total = visible_entries.len() as i64;
        let start = usize::try_from(offset.max(0)).unwrap_or(usize::MAX);
        let take = usize::try_from(limit.max(0)).unwrap_or(0);
        let page_entries = visible_entries.into_iter().skip(start).take(take).collect();
        Ok(PlaylistItemsPage {
            entries: page_entries,
            total,
        })
    }

    pub(crate) async fn create_playlist(
        &self,
        principal: AccessPrincipal,
        input: CreatePlaylistInput,
    ) -> Result<StoredPlaylist, PlaylistError> {
        let owner_user_id = principal.user_id_string();
        if owner_user_id.is_empty() {
            return Err(PlaylistError::Forbidden);
        }
        if input.is_public && !principal.is_admin {
            return Err(PlaylistError::Forbidden);
        }
        let (name, sort_name) = normalize_playlist_name(&input.name)?;
        let overview = normalize_playlist_overview(input.overview)?;
        let media_type = normalize_playlist_media_type(input.media_type.as_deref())?;
        if input.item_ids.len() > PLAYLIST_MAX_MUTATION_IDS {
            return Err(PlaylistError::InvalidItemIds);
        }
        let resolved_ids = self
            .resolve_playable_item_ids_for_add(principal, &input.item_ids)
            .await?;
        let playlist = self
            .database
            .create_playlist_with_items(
                NewPlaylist {
                    owner_user_id,
                    name,
                    sort_name,
                    overview,
                    media_type: media_type.to_owned(),
                    is_public: input.is_public,
                },
                &resolved_ids,
            )
            .await?;
        Ok(playlist)
    }

    pub async fn update_playlist(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
        input: UpdatePlaylistInput,
    ) -> Result<(), PlaylistError> {
        let Some(existing) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Err(PlaylistError::NotFound);
        };
        if !can_write_playlist(principal, &existing) {
            return Err(PlaylistError::Forbidden);
        }
        if input.is_public == Some(true) && !principal.is_admin {
            return Err(PlaylistError::Forbidden);
        }
        let (name, sort_name) = match input.name {
            Some(raw) => {
                let (name, sort_name) = normalize_playlist_name(&raw)?;
                (Some(name), Some(sort_name))
            }
            None => (None, None),
        };
        let overview = match input.overview {
            Some(raw) => Some(normalize_playlist_overview(raw)?),
            None => None,
        };
        let updated = self
            .database
            .update_playlist_metadata(
                playlist_id,
                PlaylistUpdate {
                    name,
                    sort_name,
                    overview,
                    is_public: input.is_public,
                },
            )
            .await?;
        if updated {
            Ok(())
        } else {
            Err(PlaylistError::NotFound)
        }
    }

    pub async fn add_items(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
        raw_item_ids: &[String],
    ) -> Result<(), PlaylistError> {
        let Some(existing) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Err(PlaylistError::NotFound);
        };
        if !can_write_playlist(principal, &existing) {
            return Err(PlaylistError::Forbidden);
        }
        if raw_item_ids.is_empty() || raw_item_ids.len() > PLAYLIST_MAX_MUTATION_IDS {
            return Err(PlaylistError::InvalidItemIds);
        }
        let resolved_ids = self
            .resolve_playable_item_ids_for_add(principal, raw_item_ids)
            .await?;
        match self
            .database
            .append_playlist_items(playlist_id, &resolved_ids)
            .await?
        {
            PlaylistAppendResult::NotFound => Err(PlaylistError::NotFound),
            PlaylistAppendResult::LimitExceeded => Err(PlaylistError::LimitExceeded),
            PlaylistAppendResult::Appended => Ok(()),
        }
    }

    pub async fn remove_items(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
        entry_ids: &[String],
    ) -> Result<(), PlaylistError> {
        let Some(existing) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Err(PlaylistError::NotFound);
        };
        if !can_write_playlist(principal, &existing) {
            return Err(PlaylistError::Forbidden);
        }
        if entry_ids.is_empty() || entry_ids.len() > PLAYLIST_MAX_MUTATION_IDS {
            return Err(PlaylistError::InvalidItemIds);
        }
        if self
            .database
            .remove_playlist_entries(playlist_id, entry_ids)
            .await?
        {
            Ok(())
        } else {
            Err(PlaylistError::NotFound)
        }
    }

    pub async fn move_item(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
        entry_or_media_id: &str,
        new_index: i64,
    ) -> Result<(), PlaylistError> {
        if new_index < 0 {
            return Err(PlaylistError::InvalidIndex);
        }
        let Some(existing) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Err(PlaylistError::NotFound);
        };
        if !can_write_playlist(principal, &existing) {
            return Err(PlaylistError::Forbidden);
        }
        let target_index = usize::try_from(new_index).unwrap_or(PLAYLIST_MAX_ITEMS);
        match self
            .database
            .move_playlist_entry(playlist_id, entry_or_media_id, target_index)
            .await?
        {
            PlaylistMoveResult::PlaylistNotFound | PlaylistMoveResult::EntryNotFound => {
                Err(PlaylistError::NotFound)
            }
            PlaylistMoveResult::Moved => Ok(()),
        }
    }

    /// Deletes a playlist if `playlist_id` exists and `principal` is its owner or an admin.
    /// Returns `Ok(false)` when no playlist has that ID so callers like `DELETE /Items/{id}` can
    /// fall through to media-item deletion.
    pub async fn delete_playlist(
        &self,
        principal: AccessPrincipal,
        playlist_id: &str,
    ) -> Result<bool, PlaylistError> {
        let Some(existing) = self.database.find_playlist_by_id(playlist_id).await? else {
            return Ok(false);
        };
        if !can_write_playlist(principal, &existing) {
            return Err(PlaylistError::Forbidden);
        }
        Ok(self.database.delete_playlist(playlist_id).await?)
    }

    async fn build_summary(
        &self,
        principal: AccessPrincipal,
        playlist: StoredPlaylist,
    ) -> Result<PlaylistSummary, PlaylistError> {
        let entries = self.database.list_playlist_entries(&playlist.id).await?;
        let visible_items = self.resolve_visible_items_map(principal, &entries).await?;
        let mut visible_item_count = 0i64;
        let mut cumulative_runtime_ticks = 0i64;
        let mut first_visible_item_id = None;
        let mut first_visible_poster_tag = None;
        for entry in entries {
            if let Some(item) = visible_items.get(&entry.media_item_id) {
                visible_item_count += 1;
                cumulative_runtime_ticks =
                    cumulative_runtime_ticks.saturating_add(item.runtime_ticks.unwrap_or(0).max(0));
                if first_visible_item_id.is_none() {
                    first_visible_item_id = Some(item.id.clone());
                    first_visible_poster_tag = item.poster_image_tag.clone();
                }
            }
        }
        let can_write = can_write_playlist(principal, &playlist);
        Ok(PlaylistSummary {
            playlist,
            visible_item_count,
            cumulative_runtime_ticks,
            first_visible_item_id,
            first_visible_poster_tag,
            can_write,
        })
    }

    async fn resolve_visible_items_map(
        &self,
        principal: AccessPrincipal,
        entries: &[StoredPlaylistEntry],
    ) -> Result<HashMap<String, CatalogItem>, PlaylistError> {
        if entries.is_empty() {
            return Ok(HashMap::new());
        }
        let mut unique_ids = Vec::with_capacity(entries.len());
        let mut seen = HashSet::with_capacity(entries.len());
        for entry in entries {
            if seen.insert(entry.media_item_id.as_str()) {
                unique_ids.push(entry.media_item_id.clone());
            }
        }
        self.resolve_visible_items_by_ids(principal, &unique_ids)
            .await
    }

    async fn resolve_visible_items_by_ids(
        &self,
        principal: AccessPrincipal,
        unique_ids: &[String],
    ) -> Result<HashMap<String, CatalogItem>, PlaylistError> {
        let mut by_id = HashMap::with_capacity(unique_ids.len());
        for chunk in unique_ids.chunks(PLAYLIST_VISIBILITY_BATCH_SIZE) {
            let filter = CatalogFilter {
                item_ids: Some(chunk.to_vec()),
                include_total: false,
                ..CatalogFilter::default()
            };
            let page = self
                .catalog
                .list_all_items_filtered(principal, &filter, 0, chunk.len() as i64)
                .await?;
            for item in page.items {
                by_id.insert(item.id.clone(), item);
            }
        }
        Ok(by_id)
    }

    async fn resolve_playable_item_ids_for_add(
        &self,
        principal: AccessPrincipal,
        raw_ids: &[String],
    ) -> Result<Vec<String>, PlaylistError> {
        let mut candidates = Vec::new();
        for raw_id in raw_ids {
            if candidates.len() >= PLAYLIST_MAX_MUTATION_IDS {
                break;
            }
            let remaining = PLAYLIST_MAX_MUTATION_IDS - candidates.len();
            let item = match self.catalog.find_item(principal, raw_id).await {
                Ok(Some(item)) => item,
                Ok(None) | Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                    continue;
                }
                Err(CatalogError::Storage(storage)) => return Err(PlaylistError::Storage(storage)),
            };
            match item.item_type.as_str() {
                "MOVIE" | "EPISODE" | "VIDEO" => {
                    candidates.push(item.id);
                }
                "SERIES" | "SEASON" => {
                    let expanded = self
                        .database
                        .list_container_playable_item_ids(
                            &item.id,
                            &item.item_type,
                            remaining as i64,
                        )
                        .await?;
                    candidates.extend(expanded.into_iter().take(remaining));
                }
                "BOX_SET" if item.library_id == GLOBAL_COLLECTION_LIBRARY_ID => {
                    match self
                        .catalog
                        .list_global_collection_members(principal, &item.id, 0, remaining as i64)
                        .await
                    {
                        Ok(page) => {
                            for member in page.members {
                                if matches!(
                                    member.item.item_type.as_str(),
                                    "MOVIE" | "EPISODE" | "VIDEO"
                                ) && candidates.len() < PLAYLIST_MAX_MUTATION_IDS
                                {
                                    candidates.push(member.item.id);
                                }
                            }
                        }
                        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {}
                        Err(CatalogError::Storage(storage)) => {
                            return Err(PlaylistError::Storage(storage));
                        }
                    }
                }
                "BOX_SET" => {
                    let expanded = self
                        .database
                        .list_container_playable_item_ids(&item.id, "BOX_SET", remaining as i64)
                        .await?;
                    candidates.extend(expanded.into_iter().take(remaining));
                }
                _ => {}
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique_ids = Vec::with_capacity(candidates.len());
        let mut seen = HashSet::with_capacity(candidates.len());
        for id in &candidates {
            if seen.insert(id.as_str()) {
                unique_ids.push(id.clone());
            }
        }
        let visible = self
            .resolve_visible_items_by_ids(principal, &unique_ids)
            .await?;
        Ok(candidates
            .into_iter()
            .filter(|id| visible.contains_key(id))
            .collect())
    }
}

pub(crate) fn can_read_playlist(principal: AccessPrincipal, playlist: &StoredPlaylist) -> bool {
    principal.is_admin || playlist.is_public || playlist.owner_user_id == principal.user_id_string()
}

pub(crate) fn can_write_playlist(principal: AccessPrincipal, playlist: &StoredPlaylist) -> bool {
    principal.is_admin || playlist.owner_user_id == principal.user_id_string()
}

fn normalize_playlist_name(raw: &str) -> Result<(String, String), PlaylistError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > PLAYLIST_MAX_NAME_CHARS {
        return Err(PlaylistError::InvalidName);
    }
    Ok((trimmed.to_owned(), trimmed.to_lowercase()))
}

fn normalize_playlist_overview(raw: Option<String>) -> Result<Option<String>, PlaylistError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > PLAYLIST_MAX_OVERVIEW_CHARS {
        return Err(PlaylistError::InvalidOverview);
    }
    Ok(Some(trimmed.to_owned()))
}

fn normalize_playlist_media_type(raw: Option<&str>) -> Result<&'static str, PlaylistError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok("Video"),
        Some(value) if value.eq_ignore_ascii_case("video") => Ok("Video"),
        Some(value) if value.eq_ignore_ascii_case("audio") => Ok("Audio"),
        Some(value) if value.eq_ignore_ascii_case("unknown") => Ok("Unknown"),
        Some(_) => Err(PlaylistError::InvalidMediaType),
    }
}
