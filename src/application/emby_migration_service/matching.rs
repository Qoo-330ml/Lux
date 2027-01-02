use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MigrationPageKind {
    UserState(MigrationUserStateFilter),
    PersonFavorites,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MigrationResumeCursor {
    #[serde(default)]
    pub(super) kind: Option<String>,
    #[serde(default)]
    pub(super) user_id: Option<String>,
    #[serde(default)]
    pub(super) state_filter: Option<MigrationUserStateFilter>,
    #[serde(default)]
    pub(super) start_index: u32,
}

impl MigrationResumeCursor {
    pub(super) fn parse(value: &str) -> Option<Self> {
        let cursor = serde_json::from_str::<Self>(value).ok()?;
        if cursor.user_id.is_none() || cursor.kind.is_none() {
            return None;
        }
        Some(cursor)
    }

    pub(super) fn is_state(&self, filter: MigrationUserStateFilter) -> bool {
        self.kind.as_deref() == Some("USER_STATE") && self.state_filter == Some(filter)
    }

    pub(super) fn is_person_favorites(&self) -> bool {
        self.kind.as_deref() == Some("PERSON_FAVORITES")
    }
}

pub(super) fn migration_cursor_json(cursor: Option<MigrationResumeCursor>) -> String {
    cursor
        .and_then(|cursor| serde_json::to_string(&cursor).ok())
        .unwrap_or_else(|| "{}".to_owned())
}

pub(super) fn should_lookup_handled_items(
    cursor: Option<&MigrationResumeCursor>,
    processed_count: i64,
    resume_user_index: Option<usize>,
    current_user_index: usize,
) -> bool {
    match resume_user_index {
        Some(resume_user_index) => resume_user_index == current_user_index,
        // A malformed or stale cursor cannot identify a single selected user.  Preserve the
        // durable deduplication guard for every user when such a partially processed job is
        // resumed from the beginning.
        None => cursor.is_some() || processed_count > 0,
    }
}

pub(super) fn next_migration_cursor(
    user_ids: &[String],
    user_index: usize,
    kind: MigrationPageKind,
    state_filter: Option<MigrationUserStateFilter>,
    next_start_index: Option<u32>,
    scope: &MigrationScope,
) -> Option<MigrationResumeCursor> {
    let current_user_id = user_ids.get(user_index)?.clone();
    if let Some(next_start_index) = next_start_index {
        return Some(MigrationResumeCursor {
            kind: Some(
                match kind {
                    MigrationPageKind::UserState(_) => "USER_STATE",
                    MigrationPageKind::PersonFavorites => "PERSON_FAVORITES",
                }
                .to_owned(),
            ),
            user_id: Some(current_user_id),
            state_filter,
            start_index: next_start_index,
        });
    }
    if matches!(kind, MigrationPageKind::UserState(_)) && scope.item_state {
        let current_filter = state_filter?;
        let next_filter = scope
            .selected_item_state_filters()
            .iter()
            .position(|filter| *filter == current_filter)
            .and_then(|index| scope.selected_item_state_filters().get(index + 1).copied());
        if let Some(next_filter) = next_filter {
            return Some(MigrationResumeCursor {
                kind: Some("USER_STATE".to_owned()),
                user_id: Some(current_user_id),
                state_filter: Some(next_filter),
                start_index: 0,
            });
        }
    }
    if scope.person_favorites && matches!(kind, MigrationPageKind::UserState(_)) {
        return Some(MigrationResumeCursor {
            kind: Some("PERSON_FAVORITES".to_owned()),
            user_id: Some(current_user_id),
            state_filter: None,
            start_index: 0,
        });
    }
    let next_user_id = user_ids.get(user_index + 1)?.clone();
    if scope.item_state {
        if let Some(first_filter) = scope.selected_item_state_filters().first().copied() {
            return Some(MigrationResumeCursor {
                kind: Some("USER_STATE".to_owned()),
                user_id: Some(next_user_id),
                state_filter: Some(first_filter),
                start_index: 0,
            });
        }
    }
    if scope.person_favorites {
        Some(MigrationResumeCursor {
            kind: Some("PERSON_FAVORITES".to_owned()),
            user_id: Some(next_user_id),
            state_filter: None,
            start_index: 0,
        })
    } else {
        None
    }
}

impl MigrationPageKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::UserState(MigrationUserStateFilter::Played) => "USER_STATE_PLAYED",
            Self::UserState(MigrationUserStateFilter::Favorite) => "USER_STATE_FAVORITE",
            Self::UserState(MigrationUserStateFilter::Resumable) => "USER_STATE_RESUMABLE",
            Self::PersonFavorites => "PERSON_FAVORITES",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct InvalidMigrationItem {
    pub(super) user_id: String,
    pub(super) start_index: u32,
    pub(super) range_limit: u32,
    pub(super) kind: MigrationPageKind,
}

pub(super) struct RecoveredMigrationPage {
    pub(super) page: MigrationItemPage,
    pub(super) invalid_items: Vec<InvalidMigrationItem>,
    pub(super) source_rpc_calls: u64,
    pub(super) source_rate_limited_rpc_calls: u64,
    pub(super) source_read_ms: u128,
}

/// Owns one read-ahead page and cancels it if the current page cannot be
/// committed.  Dropping a Tokio join handle normally detaches its task; that
/// would let a cancelled migration keep consuming source pages, so this
/// wrapper aborts an unconsumed read explicitly.
pub(super) struct MigrationPagePrefetch {
    pub(super) handle:
        Option<tokio::task::JoinHandle<Result<RecoveredMigrationPage, EmbyMigrationServiceError>>>,
}

impl MigrationPagePrefetch {
    pub(super) fn new(
        handle: tokio::task::JoinHandle<Result<RecoveredMigrationPage, EmbyMigrationServiceError>>,
    ) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    pub(super) async fn join(
        mut self,
    ) -> Result<RecoveredMigrationPage, EmbyMigrationServiceError> {
        let Some(handle) = self.handle.take() else {
            return Err(EmbyMigrationServiceError::InvalidState);
        };
        handle
            .await
            .map_err(|_| EmbyMigrationServiceError::InvalidState)?
    }
}

impl Drop for MigrationPagePrefetch {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.as_ref() {
            handle.abort();
        }
    }
}

pub(super) fn assemble_recovered_migration_page(
    start_index: u32,
    requested_limit: u32,
    mut pages: Vec<(u32, MigrationItemPage)>,
    invalid_items: Vec<InvalidMigrationItem>,
) -> RecoveredMigrationPage {
    pages.sort_unstable_by_key(|(page_start, _)| *page_start);
    let total_record_count = pages.iter().find_map(|(_, page)| page.total_record_count);
    let requested_end = start_index.saturating_add(requested_limit);
    let next_start_index = if pages.len() == 1 && invalid_items.is_empty() {
        // Normal unsplit page: trust the plugin's computed cursor so truncated
        // pages never skip items and terminal pages with unknown totals terminate.
        pages[0].1.next_start_index
    } else {
        match total_record_count {
            Some(total) => {
                if invalid_items.is_empty() {
                    pages
                        .iter()
                        .filter_map(|(_, page)| page.next_start_index)
                        .max()
                        .filter(|next| *next < total)
                } else {
                    (requested_end < total).then_some(requested_end)
                }
            }
            None => {
                let any_valid_items = pages.iter().any(|(_, page)| !page.items.is_empty());
                pages
                    .iter()
                    .filter_map(|(_, page)| page.next_start_index)
                    .max()
                    .or_else(|| {
                        (!any_valid_items
                            && !invalid_items.is_empty()
                            && requested_end > start_index)
                            .then_some(requested_end)
                    })
            }
        }
    };
    let history_capability = pages
        .first()
        .map(|(_, page)| page.history_capability)
        .unwrap_or(HistoryCapability::ItemState);
    let items = pages.into_iter().flat_map(|(_, page)| page.items).collect();

    RecoveredMigrationPage {
        page: MigrationItemPage {
            items,
            start_index,
            total_record_count,
            next_start_index,
            history_capability,
        },
        invalid_items,
        source_rpc_calls: 0,
        source_rate_limited_rpc_calls: 0,
        source_read_ms: 0,
    }
}

pub(super) fn is_invalid_migration_response(error: &PluginServiceError) -> bool {
    match error {
        PluginServiceError::InvalidResponse => true,
        PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, .. }) => {
            code.eq_ignore_ascii_case("PLUGIN_INVALID_RESPONSE")
        }
        PluginServiceError::Runtime(PluginRuntimeError::Protocol(message)) => {
            let lower = message.to_ascii_lowercase();
            lower.contains("too large") || lower.contains("frame") || lower.contains("limit")
        }
        _ => false,
    }
}

pub(super) fn is_rate_limited_migration_response(error: &PluginServiceError) -> bool {
    matches!(
        error,
        PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, .. })
            if code.eq_ignore_ascii_case("PLUGIN_RATE_LIMITED")
    )
}

pub(super) fn invalid_item_report_id(invalid: &InvalidMigrationItem) -> String {
    format!(
        "invalid:{}:{}:{}",
        invalid.kind.as_str(),
        invalid.user_id,
        invalid.start_index
    )
}

pub(super) fn invalid_item_report_detail(invalid: &InvalidMigrationItem) -> String {
    serde_json::to_string(&json!({
        "reason": if invalid.range_limit > 1 {
            "PLUGIN_INVALID_RESPONSE_RECOVERY_BUDGET"
        } else {
            "PLUGIN_INVALID_RESPONSE"
        },
        "pageKind": invalid.kind.as_str(),
        "sourceUserId": invalid.user_id,
        "sourceStartIndex": invalid.start_index,
        "sourceRangeLimit": invalid.range_limit,
    }))
    .unwrap_or_else(|_| "{}".to_owned())
}

pub(super) fn invalid_person_favorite_report(
    invalid: &InvalidMigrationItem,
) -> EmbyMigrationPersonFavoriteBatch {
    let report_id = invalid_item_report_id(invalid);
    EmbyMigrationPersonFavoriteBatch {
        emby_user_id: invalid.user_id.clone(),
        emby_person_id: report_id.clone(),
        emby_person_name: "Invalid Emby person response".to_owned(),
        lux_user_id: None,
        lux_person_id: None,
        provider_ids_json: "{}".to_owned(),
        match_method: "UNMATCHED".to_owned(),
        confidence: None,
        status: "SKIPPED".to_owned(),
        state_hash: report_id,
        detail_json: invalid_item_report_detail(invalid),
        error: Some("PLUGIN_INVALID_RESPONSE".to_owned()),
    }
}

pub(super) fn empty_migration_page(start_index: u32) -> MigrationItemPage {
    MigrationItemPage {
        items: Vec::new(),
        start_index,
        total_record_count: None,
        next_start_index: None,
        history_capability: HistoryCapability::ItemState,
    }
}

pub(super) fn split_migration_page_range(
    start_index: u32,
    limit: u32,
) -> Option<((u32, u32), (u32, u32))> {
    if limit <= 1 {
        return None;
    }
    let left_limit = limit / 2;
    let right_limit = limit - left_limit;
    Some((
        (start_index, left_limit),
        (start_index.saturating_add(left_limit), right_limit),
    ))
}

pub(super) fn collect_recorded_state_items(
    items: Vec<MigrationItem>,
    seen_emby_item_ids: &mut HashSet<String>,
) -> Vec<MigrationItem> {
    items
        .into_iter()
        .filter_map(|item| {
            let has_recorded_state = item
                .user_data
                .as_ref()
                .is_some_and(MigrationUserData::has_recorded_state);
            if has_recorded_state && seen_emby_item_ids.insert(item.id.clone()) {
                Some(item)
            } else {
                None
            }
        })
        .collect()
}

pub(super) fn retain_unhandled_state_items(
    items: Vec<MigrationItem>,
    handled_item_ids: &HashSet<String>,
) -> Vec<MigrationItem> {
    items
        .into_iter()
        .filter(|item| !handled_item_ids.contains(&item.id))
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MigrationLuxLibraryIdentity {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) root_paths: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SourceLibraryMatch {
    Matched(String),
    Unmatched,
    Ambiguous,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MigrationSourceLibraryMapping {
    pub(super) source_id: String,
    pub(super) source_guid: Option<String>,
    pub(super) resolution: SourceLibraryMatch,
}

impl MigrationSourceLibraryMapping {
    pub(super) fn lux_library_id(&self) -> Option<&str> {
        match &self.resolution {
            SourceLibraryMatch::Matched(library_id) => Some(library_id.as_str()),
            SourceLibraryMatch::Unmatched | SourceLibraryMatch::Ambiguous => None,
        }
    }

    pub(super) fn matches_enabled_folder(&self, folder_id: &str) -> bool {
        let trimmed = folder_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed == self.source_id {
            return true;
        }
        let normalized_target = normalize_folder_match_key(trimmed);
        if normalized_target.is_empty() {
            return false;
        }
        if normalize_folder_match_key(&self.source_id) == normalized_target {
            return true;
        }
        self.source_guid
            .as_deref()
            .is_some_and(|guid| normalize_folder_match_key(guid) == normalized_target)
    }
}

pub(super) fn normalize_folder_match_key(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| *character != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn precompute_source_library_mappings(
    source_folders: &[MigrationLibraryFolder],
    lux_libraries: &[MigrationLuxLibraryIdentity],
) -> Vec<MigrationSourceLibraryMapping> {
    let mut source_name_counts = HashMap::<String, usize>::new();
    for folder in source_folders {
        let normalized_name = normalize_title(&folder.name);
        if !normalized_name.is_empty() {
            *source_name_counts.entry(normalized_name).or_default() += 1;
        }
    }
    source_folders
        .iter()
        .map(|folder| {
            let normalized_name = normalize_title(&folder.name);
            let duplicate_source_name = source_name_counts
                .get(&normalized_name)
                .copied()
                .unwrap_or_default()
                > 1;
            MigrationSourceLibraryMapping {
                source_id: folder.id.clone(),
                source_guid: folder.guid.clone(),
                resolution: resolve_lux_library(folder, lux_libraries, duplicate_source_name),
            }
        })
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum LibraryAccessPlan {
    Disabled,
    Exact(HashSet<String>),
    Derived,
    Unavailable,
}

impl LibraryAccessPlan {
    /// Determines whether an item can be imported for the source user's mapped libraries.
    ///
    /// `Derived` is retained for older Emby sources that cannot return library folders: the
    /// existing import-derived ACL behavior remains compatible, while `Unavailable` is used
    /// for an explicit but ambiguous folder mapping and must deny writes.
    pub(super) fn allows(&self, library_id: Option<&str>) -> bool {
        match self {
            Self::Disabled | Self::Derived => true,
            Self::Exact(library_ids) => {
                library_id.is_some_and(|library_id| library_ids.contains(library_id))
            }
            Self::Unavailable => false,
        }
    }
}

pub(super) fn target_library_is_selected(
    selected_library_ids: Option<&HashSet<String>>,
    library_id: Option<&str>,
) -> bool {
    match selected_library_ids {
        None => true,
        Some(selected_library_ids) => {
            library_id.is_some_and(|library_id| selected_library_ids.contains(library_id))
        }
    }
}

pub(super) fn restrict_library_access_plan(
    plan: LibraryAccessPlan,
    selected_library_ids: Option<&HashSet<String>>,
) -> LibraryAccessPlan {
    match (plan, selected_library_ids) {
        (LibraryAccessPlan::Exact(library_ids), Some(selected_library_ids)) => {
            LibraryAccessPlan::Exact(
                library_ids
                    .into_iter()
                    .filter(|library_id| selected_library_ids.contains(library_id))
                    .collect(),
            )
        }
        (plan, _) => plan,
    }
}

/// Returns the source virtual-folder IDs that can contribute to the selected
/// Lux libraries for a user.  `None` means the source did not provide enough
/// folder identity data to prove a safe source-side restriction; callers must
/// then retain the legacy target-side filtering behaviour.
#[cfg(test)]
pub(super) fn source_library_ids_for_user(
    user: &MigrationUser,
    source_folders: Option<&[MigrationLibraryFolder]>,
    lux_libraries: &[MigrationLuxLibraryIdentity],
    selected_library_ids: &HashSet<String>,
) -> Option<Vec<String>> {
    let source_folders = source_folders?;
    let mappings = precompute_source_library_mappings(source_folders, lux_libraries);
    Some(source_library_ids_for_user_with_mappings(
        user,
        &mappings,
        selected_library_ids,
    ))
}

pub(super) fn source_library_ids_for_user_with_mappings(
    user: &MigrationUser,
    source_library_mappings: &[MigrationSourceLibraryMapping],
    selected_library_ids: &HashSet<String>,
) -> Vec<String> {
    let mut source_ids = source_library_mappings
        .iter()
        .filter(|mapping| {
            user.enable_all_folders
                || user
                    .enabled_folders
                    .iter()
                    .any(|id| mapping.matches_enabled_folder(id))
        })
        .filter_map(|mapping| {
            mapping
                .lux_library_id()
                .filter(|lux_library_id| selected_library_ids.contains(*lux_library_id))
                .map(|_| mapping.source_id.clone())
        })
        .collect::<Vec<_>>();
    source_ids.sort_unstable();
    source_ids.dedup();
    source_ids
}

/// Return a source-side library filter only when the mapping is complete
/// enough to prove that it cannot hide an item that belongs to a selected
/// target library.  A user with `EnableAllFolders` can read every Emby
/// virtual folder, so an unknown mapping must not be interpreted as an empty
/// source scope: the item may still belong to a selected Lux library whose
/// path/name could not be matched.  Restricted users retain the exact
/// library-access plan behavior, emitting Emby `ItemId`s only for matched
/// enabled folders.
pub(super) fn source_library_filter_for_user(
    user: &MigrationUser,
    source_library_mappings: &[MigrationSourceLibraryMapping],
    selected_library_ids: &HashSet<String>,
) -> Option<Vec<String>> {
    if user.enable_all_folders
        && source_library_mappings
            .iter()
            .any(|mapping| !matches!(mapping.resolution, SourceLibraryMatch::Matched(_)))
    {
        return None;
    }
    Some(source_library_ids_for_user_with_mappings(
        user,
        source_library_mappings,
        selected_library_ids,
    ))
}

pub(super) fn source_filter_has_candidates(
    filtered_reads: bool,
    source_library_ids: Option<&[String]>,
) -> bool {
    !filtered_reads || source_library_ids.is_none_or(|library_ids| !library_ids.is_empty())
}

pub(super) fn migration_source_filtering_enabled(
    supports_filtered_reads: bool,
    scope: &MigrationScope,
    target_library_ids: Option<&HashSet<String>>,
    users: &[MigrationUser],
) -> bool {
    supports_filtered_reads
        && scope.item_state
        && (target_library_ids.is_some() || users.iter().any(|user| !user.enable_all_folders))
}

pub(super) fn should_prefetch_source_page(rate_limited_rpc_calls: u64) -> bool {
    rate_limited_rpc_calls == 0
}

#[cfg(test)]
pub(super) fn map_enabled_library_ids(
    user: &MigrationUser,
    source_folders: Option<&[MigrationLibraryFolder]>,
    lux_libraries: &[MigrationLuxLibraryIdentity],
) -> HashSet<String> {
    let Some(source_folders) = source_folders else {
        return HashSet::new();
    };
    let mappings = precompute_source_library_mappings(source_folders, lux_libraries);
    mappings
        .iter()
        .filter(|mapping| {
            user.enabled_folders
                .iter()
                .any(|id| mapping.matches_enabled_folder(id))
        })
        .filter_map(|mapping| mapping.lux_library_id().map(ToOwned::to_owned))
        .collect()
}

#[cfg(test)]
pub(super) fn map_enabled_library_ids_checked(
    user: &MigrationUser,
    source_folders: Option<&[MigrationLibraryFolder]>,
    lux_libraries: &[MigrationLuxLibraryIdentity],
) -> Option<HashSet<String>> {
    let source_folders = source_folders?;
    let mappings = precompute_source_library_mappings(source_folders, lux_libraries);
    map_enabled_library_ids_checked_with_mappings(user, &mappings)
}

pub(super) fn map_enabled_library_ids_checked_with_mappings(
    user: &MigrationUser,
    source_library_mappings: &[MigrationSourceLibraryMapping],
) -> Option<HashSet<String>> {
    let mut mapped = HashSet::new();
    for mapping in source_library_mappings {
        if !user
            .enabled_folders
            .iter()
            .any(|id| mapping.matches_enabled_folder(id))
        {
            continue;
        }
        match &mapping.resolution {
            SourceLibraryMatch::Matched(library_id) => {
                mapped.insert(library_id.clone());
            }
            SourceLibraryMatch::Unmatched => {
                // Emby libraries without a Lux counterpart (e.g. Music or Photos)
                // should not invalidate access to matched Lux libraries.
            }
            SourceLibraryMatch::Ambiguous => {
                return None;
            }
        }
    }
    Some(mapped)
}

pub(super) fn resolve_lux_library(
    source_folder: &MigrationLibraryFolder,
    lux_libraries: &[MigrationLuxLibraryIdentity],
    duplicate_source_name: bool,
) -> SourceLibraryMatch {
    let normalized_name = normalize_title(&source_folder.name);
    let source_paths = source_folder
        .locations
        .iter()
        .map(|path| normalize_library_path(path))
        .filter(|path| !path.is_empty())
        .collect::<HashSet<_>>();
    let path_matches = if source_paths.is_empty() {
        Vec::new()
    } else {
        lux_libraries
            .iter()
            .filter(|library| {
                library
                    .root_paths
                    .iter()
                    .map(|path| normalize_library_path(path))
                    .any(|path| source_paths.contains(&path))
            })
            .collect::<Vec<_>>()
    };
    if path_matches.len() == 1 {
        return SourceLibraryMatch::Matched(path_matches[0].id.clone());
    }
    if path_matches.len() > 1 {
        let narrowed = path_matches
            .into_iter()
            .filter(|library| {
                !normalized_name.is_empty() && normalize_title(&library.name) == normalized_name
            })
            .collect::<Vec<_>>();
        return if narrowed.len() == 1 && !duplicate_source_name {
            SourceLibraryMatch::Matched(narrowed[0].id.clone())
        } else {
            SourceLibraryMatch::Ambiguous
        };
    }

    if normalized_name.is_empty() {
        return SourceLibraryMatch::Unmatched;
    }
    let name_matches = lux_libraries
        .iter()
        .filter(|library| normalize_title(&library.name) == normalized_name)
        .collect::<Vec<_>>();
    match name_matches.len() {
        0 => SourceLibraryMatch::Unmatched,
        1 if !duplicate_source_name => SourceLibraryMatch::Matched(name_matches[0].id.clone()),
        _ => SourceLibraryMatch::Ambiguous,
    }
}

#[cfg(test)]
pub(super) fn match_lux_library(
    source_folder: &MigrationLibraryFolder,
    lux_libraries: &[MigrationLuxLibraryIdentity],
) -> Option<String> {
    match resolve_lux_library(source_folder, lux_libraries, false) {
        SourceLibraryMatch::Matched(library_id) => Some(library_id),
        SourceLibraryMatch::Unmatched | SourceLibraryMatch::Ambiguous => None,
    }
}

pub(super) fn normalize_library_path(value: &str) -> String {
    let value = value.trim().replace('\\', "/");
    if value == "/" {
        return value;
    }
    value.trim_end_matches('/').to_owned()
}

pub(super) fn migration_user_update(source_user: &MigrationUser) -> UserUpdate<'_> {
    UserUpdate {
        is_disabled: Some(source_user.is_disabled),
        can_remote_access: Some(source_user.enable_remote_access),
        can_download: Some(source_user.enable_content_downloading),
        ..UserUpdate::default()
    }
}

pub(super) fn migration_user_profile_changed(
    lux_user: &UserRecord,
    source_user: &MigrationUser,
) -> bool {
    lux_user.is_disabled != source_user.is_disabled
        || lux_user.can_remote_access != source_user.enable_remote_access
        || lux_user.can_download != source_user.enable_content_downloading
}

pub(super) fn is_migratable_person_favorite(item: &MigrationItem) -> bool {
    item.item_type == "Person"
        && item
            .user_data
            .as_ref()
            .is_none_or(|user_data| user_data.is_favorite)
}

pub(super) struct MatchOutcome {
    pub(super) lux_item_id: Option<String>,
    pub(super) method: &'static str,
    pub(super) confidence: Option<i64>,
    pub(super) status: &'static str,
}

pub(super) struct MigrationPageIdentityIndexes {
    pub(super) selected: MigrationMediaIdentityIndex,
    pub(super) excluded_fallback: Option<MigrationMediaIdentityIndex>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct MigrationMediaItemCacheKey {
    pub(super) lookup: MigrationMediaIdentityLookup,
    pub(super) target_library_ids: Option<Vec<String>>,
}

pub(super) struct MigrationMediaIdentityCache {
    pub(super) max_entries: usize,
    pub(super) max_identities: usize,
    pub(super) item_entries: HashMap<MigrationMediaItemCacheKey, Vec<StoredMigrationMediaIdentity>>,
    pub(super) item_identity_count: usize,
}

impl MigrationMediaIdentityCache {
    pub(super) fn new(max_entries: usize, max_identities: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_identities: max_identities.max(1),
            item_entries: HashMap::new(),
            item_identity_count: 0,
        }
    }

    pub(super) fn get_item(
        &self,
        key: &MigrationMediaItemCacheKey,
    ) -> Option<&[StoredMigrationMediaIdentity]> {
        self.item_entries.get(key).map(Vec::as_slice)
    }

    pub(super) fn insert_item(
        &mut self,
        key: MigrationMediaItemCacheKey,
        identities: Vec<StoredMigrationMediaIdentity>,
    ) {
        let count = identities.len();
        if count > self.max_identities {
            return;
        }
        let existing_count = self
            .item_entries
            .get(&key)
            .map(Vec::len)
            .unwrap_or_default();
        let projected = self
            .item_identity_count
            .saturating_sub(existing_count)
            .saturating_add(count);
        if (!self.item_entries.contains_key(&key) && self.item_entries.len() >= self.max_entries)
            || projected > self.max_identities
        {
            // A whole-cache eviction is deliberate: the cache is a bounded
            // acceleration layer for one migration run, not a second index.
            self.item_entries.clear();
            self.item_identity_count = 0;
        }
        if let Some(previous) = self.item_entries.insert(key, identities) {
            self.item_identity_count = self.item_identity_count.saturating_sub(previous.len());
        }
        self.item_identity_count = self.item_identity_count.saturating_add(count);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.item_entries.len()
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct MigrationPersonIdentityCacheKey {
    pub(super) lookups: Vec<MigrationPersonIdentityLookup>,
}

pub(super) struct MigrationPersonIdentityCache {
    pub(super) max_entries: usize,
    pub(super) max_identities: usize,
    pub(super) identity_count: usize,
    pub(super) entries: HashMap<MigrationPersonIdentityCacheKey, MigrationPersonIdentityIndex>,
}

impl MigrationPersonIdentityCache {
    pub(super) fn new(max_entries: usize, max_identities: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_identities: max_identities.max(1),
            identity_count: 0,
            entries: HashMap::new(),
        }
    }

    pub(super) fn get(
        &self,
        key: &MigrationPersonIdentityCacheKey,
    ) -> Option<&MigrationPersonIdentityIndex> {
        self.entries.get(key)
    }

    pub(super) fn insert(
        &mut self,
        key: MigrationPersonIdentityCacheKey,
        index: MigrationPersonIdentityIndex,
    ) {
        let identity_count = index.identity_count();
        if identity_count > self.max_identities {
            return;
        }
        let existing_identity_count = self
            .entries
            .get(&key)
            .map(MigrationPersonIdentityIndex::identity_count)
            .unwrap_or_default();
        let projected_identity_count = self
            .identity_count
            .saturating_sub(existing_identity_count)
            .saturating_add(identity_count);
        if (!self.entries.contains_key(&key) && self.entries.len() >= self.max_entries)
            || projected_identity_count > self.max_identities
        {
            // The cache is a bounded acceleration layer for one migration run,
            // not a second copy of the canonical people index.
            self.entries.clear();
            self.identity_count = 0;
        }
        if let Some(previous) = self.entries.insert(key, index) {
            self.identity_count = self
                .identity_count
                .saturating_sub(previous.identity_count());
        }
        self.identity_count = self.identity_count.saturating_add(identity_count);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone)]
pub(super) struct MigrationMediaIdentityIndex {
    pub(super) identities: Vec<StoredMigrationMediaIdentity>,
    pub(super) by_id: HashMap<String, usize>,
    pub(super) by_provider: HashMap<(String, String, String), Vec<usize>>,
    pub(super) by_title: HashMap<(String, String), Vec<usize>>,
    pub(super) by_series_season: HashMap<(String, i64), Vec<usize>>,
    pub(super) by_series_episode: HashMap<(String, i64, i64), Vec<usize>>,
}

impl MigrationMediaIdentityIndex {
    pub(super) fn new(identities: Vec<StoredMigrationMediaIdentity>) -> Self {
        let mut by_provider = HashMap::new();
        let mut by_title = HashMap::new();
        let mut by_id = HashMap::new();
        let mut by_series_season = HashMap::<(String, i64), Vec<usize>>::new();
        let mut by_series_episode = HashMap::<(String, i64, i64), Vec<usize>>::new();
        for (index, identity) in identities.iter().enumerate() {
            by_id.insert(identity.id.clone(), index);
            by_title
                .entry((identity.item_type.clone(), normalize_title(&identity.title)))
                .or_insert_with(Vec::new)
                .push(index);
            if let Some(series_id) = identity.series_id.as_deref() {
                if identity.item_type == "SEASON"
                    && let Some(season_number) = identity.season_number
                {
                    by_series_season
                        .entry((series_id.to_owned(), season_number))
                        .or_default()
                        .push(index);
                } else if identity.item_type == "EPISODE"
                    && let (Some(season_number), Some(episode_number)) =
                        (identity.season_number, identity.episode_number)
                {
                    by_series_episode
                        .entry((series_id.to_owned(), season_number, episode_number))
                        .or_default()
                        .push(index);
                }
            }
            let Some(provider_ids_json) = identity.provider_ids_json.as_deref() else {
                continue;
            };
            let Ok(provider_ids) = serde_json::from_str::<std::collections::BTreeMap<String, String>>(
                provider_ids_json,
            ) else {
                continue;
            };
            for (provider, value) in provider_ids {
                let normalized_value = value.trim().to_ascii_lowercase();
                if normalized_value.is_empty() {
                    continue;
                }
                by_provider
                    .entry((
                        identity.item_type.clone(),
                        provider.trim().to_ascii_lowercase(),
                        normalized_value,
                    ))
                    .or_insert_with(Vec::new)
                    .push(index);
            }
        }
        Self {
            identities,
            by_id,
            by_provider,
            by_title,
            by_series_season,
            by_series_episode,
        }
    }

    pub(super) fn library_id(&self, item_id: &str) -> Option<String> {
        self.by_id
            .get(item_id)
            .and_then(|index| self.identities.get(*index))
            .map(|identity| identity.library_id.clone())
    }
}

pub(super) fn migration_media_identity_lookups(
    items: &[MigrationItem],
) -> Vec<MigrationMediaIdentityLookup> {
    migration_media_identity_lookups_with_series_context(items, None)
}

pub(super) fn migration_media_identity_lookups_with_series_context(
    items: &[MigrationItem],
    emby_to_lux_series_ids: Option<&HashMap<String, String>>,
) -> Vec<MigrationMediaIdentityLookup> {
    let mut lookups = items
        .iter()
        .filter_map(|item| {
            let item_type = match item.item_type.as_str() {
                "Movie" => "MOVIE",
                "Series" => "SERIES",
                "Season" => "SEASON",
                "Episode" => "EPISODE",
                _ => return None,
            };
            let mut provider_ids = item
                .provider_ids
                .iter()
                .filter_map(|(provider, provider_id)| {
                    let provider = provider.trim().to_ascii_lowercase();
                    let provider_id = provider_id.trim().to_ascii_lowercase();
                    (!provider.is_empty() && !provider_id.is_empty())
                        .then_some((provider, provider_id))
                })
                .collect::<Vec<_>>();
            provider_ids.sort_unstable();
            provider_ids.dedup();
            let series_id = if matches!(item_type, "SEASON" | "EPISODE") {
                item.series_id
                    .as_deref()
                    .and_then(|emby_series_id| emby_to_lux_series_ids?.get(emby_series_id))
                    .cloned()
            } else {
                None
            };
            let (season_number, episode_number) = match item_type {
                "SEASON" => (item.index_number, None),
                "EPISODE" => (item.parent_index_number, item.index_number),
                _ => (None, None),
            };
            Some(MigrationMediaIdentityLookup {
                item_type: item_type.to_owned(),
                title: item.name.clone(),
                title_pattern: migration_title_like_pattern(&item.name),
                production_year: item.production_year,
                series_id,
                season_number,
                episode_number,
                provider_ids,
            })
        })
        .collect::<Vec<_>>();
    // A source page can contain duplicate records (for example when multiple
    // state filters overlap).  Identical lookup keys produce identical SQL
    // predicates, so collapse them before reaching storage to reduce bound
    // parameters and candidate rows without changing match semantics.
    lookups.sort_unstable_by(|left, right| {
        left.item_type
            .cmp(&right.item_type)
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.title_pattern.cmp(&right.title_pattern))
            .then_with(|| left.production_year.cmp(&right.production_year))
            .then_with(|| left.series_id.cmp(&right.series_id))
            .then_with(|| left.season_number.cmp(&right.season_number))
            .then_with(|| left.episode_number.cmp(&right.episode_number))
            .then_with(|| left.provider_ids.cmp(&right.provider_ids))
    });
    lookups.dedup();
    lookups
}

pub(super) fn migration_person_identity_lookups(
    items: &[MigrationItem],
) -> Vec<MigrationPersonIdentityLookup> {
    let mut lookups = items
        .iter()
        .filter_map(|item| {
            let normalized_name = normalize_person_name(&item.name);
            let mut provider_ids = item
                .provider_ids
                .iter()
                .filter_map(|(provider, provider_id)| {
                    let provider = normalize_person_provider(provider);
                    let provider_id = provider_id.trim().to_ascii_lowercase();
                    (!provider.is_empty() && !provider_id.is_empty())
                        .then_some((provider, provider_id))
                })
                .collect::<Vec<_>>();
            provider_ids.sort_unstable();
            provider_ids.dedup();
            if normalized_name.is_empty() && provider_ids.is_empty() {
                None
            } else {
                Some(MigrationPersonIdentityLookup {
                    normalized_name,
                    provider_ids,
                })
            }
        })
        .collect::<Vec<_>>();
    lookups.sort_unstable_by(|left, right| {
        left.normalized_name
            .cmp(&right.normalized_name)
            .then_with(|| left.provider_ids.cmp(&right.provider_ids))
    });
    lookups.dedup();
    lookups
}

#[derive(Clone)]
pub(super) struct MigrationPersonIdentityIndex {
    pub(super) by_provider: HashMap<(String, String), Vec<String>>,
    pub(super) by_name: HashMap<String, Vec<String>>,
    pub(super) identity_count: usize,
}

impl MigrationPersonIdentityIndex {
    pub(super) fn new(identities: Vec<StoredMigrationPersonIdentity>) -> Self {
        let mut by_provider: HashMap<(String, String), Vec<String>> = HashMap::new();
        let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
        let mut identity_ids = HashSet::new();
        for identity in identities {
            identity_ids.insert(identity.id.clone());
            let normalized_name = normalize_person_name(&identity.display_name);
            if !normalized_name.is_empty() {
                let ids = by_name.entry(normalized_name).or_default();
                if !ids.iter().any(|id| id == &identity.id) {
                    ids.push(identity.id.clone());
                }
            }
            if let (Some(provider), Some(provider_id)) = (identity.provider, identity.provider_id) {
                let normalized_provider_id = provider_id.trim().to_ascii_lowercase();
                if !normalized_provider_id.is_empty() {
                    let ids = by_provider
                        .entry((normalize_person_provider(&provider), normalized_provider_id))
                        .or_default();
                    if !ids.iter().any(|id| id == &identity.id) {
                        ids.push(identity.id.clone());
                    }
                }
            }
        }
        for ids in by_provider.values_mut() {
            ids.sort_unstable();
        }
        for ids in by_name.values_mut() {
            ids.sort_unstable();
        }
        Self {
            by_provider,
            by_name,
            identity_count: identity_ids.len(),
        }
    }

    pub(super) fn identity_count(&self) -> usize {
        self.identity_count
    }
}

pub(super) struct PersonMatchOutcome {
    pub(super) lux_person_id: Option<String>,
    pub(super) method: &'static str,
    pub(super) confidence: Option<i64>,
    pub(super) status: &'static str,
}

impl PersonMatchOutcome {
    pub(super) fn unmatched() -> Self {
        Self {
            lux_person_id: None,
            method: "UNMATCHED",
            confidence: None,
            status: "UNMATCHED",
        }
    }
}

pub(super) fn match_item(
    item: &MigrationItem,
    index: &MigrationMediaIdentityIndex,
) -> MatchOutcome {
    match_item_with_series_context(item, index, None)
}

pub(super) fn match_item_with_series_context(
    item: &MigrationItem,
    index: &MigrationMediaIdentityIndex,
    emby_to_lux_series_ids: Option<&HashMap<String, String>>,
) -> MatchOutcome {
    let expected_type = match item.item_type.as_str() {
        "Movie" => "MOVIE",
        "Series" => "SERIES",
        "Season" => "SEASON",
        "Episode" => "EPISODE",
        _ => return unmatched("unsupported item type"),
    };
    let expected_lux_series_id = item
        .series_id
        .as_deref()
        .and_then(|series_id| emby_to_lux_series_ids?.get(series_id))
        .map(String::as_str);
    let mut provider_matches = HashSet::new();
    for (source_key, source_value) in &item.provider_ids {
        let normalized_value = source_value.trim().to_ascii_lowercase();
        if normalized_value.is_empty() {
            continue;
        }
        if let Some(candidates) = index.by_provider.get(&(
            expected_type.to_owned(),
            source_key.trim().to_ascii_lowercase(),
            normalized_value,
        )) {
            provider_matches.extend(candidates.iter().copied());
        }
    }
    if let Some(lux_series_id) = expected_lux_series_id
        && provider_matches.len() > 1
        && matches!(expected_type, "SEASON" | "EPISODE")
    {
        let narrowed = provider_matches
            .iter()
            .copied()
            .filter(|candidate_index| {
                index
                    .identities
                    .get(*candidate_index)
                    .and_then(|identity| identity.series_id.as_deref())
                    == Some(lux_series_id)
            })
            .collect::<HashSet<_>>();
        if !narrowed.is_empty() {
            provider_matches = narrowed;
        }
    }
    if provider_matches.len() == 1 {
        let method = if item
            .provider_ids
            .keys()
            .any(|key| key.eq_ignore_ascii_case("Tmdb"))
        {
            "TMDB_ID"
        } else {
            "PROVIDER_ID"
        };
        return MatchOutcome {
            lux_item_id: provider_matches
                .into_iter()
                .next()
                .and_then(|candidate_index| {
                    index
                        .identities
                        .get(candidate_index)
                        .map(|identity| identity.id.clone())
                }),
            method,
            confidence: Some(100),
            status: "MATCHED",
        };
    }
    if provider_matches.len() > 1 {
        return MatchOutcome {
            lux_item_id: None,
            method: "CONFLICT",
            confidence: None,
            status: "CONFLICT",
        };
    }

    if let Some(lux_series_id) = expected_lux_series_id {
        match expected_type {
            "EPISODE" => {
                if let (Some(season_number), Some(episode_number)) =
                    (item.parent_index_number, item.index_number)
                    && let Some(candidates) = index.by_series_episode.get(&(
                        lux_series_id.to_owned(),
                        season_number,
                        episode_number,
                    ))
                {
                    let mut candidates = candidates.clone();
                    if candidates.len() > 1 {
                        let normalized_title = normalize_title(&item.name);
                        if !normalized_title.is_empty() {
                            let narrowed = candidates
                                .iter()
                                .copied()
                                .filter(|candidate_index| {
                                    index
                                        .identities
                                        .get(*candidate_index)
                                        .is_some_and(|identity| {
                                            normalize_title(&identity.title) == normalized_title
                                        })
                                })
                                .collect::<Vec<_>>();
                            if !narrowed.is_empty() {
                                candidates = narrowed;
                            }
                        }
                    }
                    if candidates.len() == 1 {
                        return MatchOutcome {
                            lux_item_id: index
                                .identities
                                .get(candidates[0])
                                .map(|identity| identity.id.clone()),
                            method: "EPISODE_KEY",
                            confidence: Some(95),
                            status: "MATCHED",
                        };
                    }
                    if candidates.len() > 1 {
                        return MatchOutcome {
                            lux_item_id: None,
                            method: "CONFLICT",
                            confidence: None,
                            status: "CONFLICT",
                        };
                    }
                }
            }
            "SEASON" => {
                if let Some(season_number) = item.index_number
                    && let Some(candidates) = index
                        .by_series_season
                        .get(&(lux_series_id.to_owned(), season_number))
                {
                    if candidates.len() == 1 {
                        return MatchOutcome {
                            lux_item_id: index
                                .identities
                                .get(candidates[0])
                                .map(|identity| identity.id.clone()),
                            method: "EPISODE_KEY",
                            confidence: Some(95),
                            status: "MATCHED",
                        };
                    }
                    if candidates.len() > 1 {
                        return MatchOutcome {
                            lux_item_id: None,
                            method: "CONFLICT",
                            confidence: None,
                            status: "CONFLICT",
                        };
                    }
                }
            }
            _ => {}
        }
    }

    let title = normalize_title(&item.name);
    if title.is_empty() {
        return unmatched("empty title");
    }
    let mut title_matches = index
        .by_title
        .get(&(expected_type.to_owned(), title))
        .cloned()
        .unwrap_or_default();
    title_matches.retain(|candidate_index| {
        let Some(identity) = index.identities.get(*candidate_index) else {
            return false;
        };
        let year_ok = match (item.production_year, identity.production_year) {
            (Some(source_year), Some(target_year)) => (source_year - target_year).abs() <= 1,
            _ => true,
        };
        let series_ok = match (expected_type, expected_lux_series_id) {
            ("SEASON" | "EPISODE", Some(lux_series_id)) => {
                identity.series_id.as_deref() == Some(lux_series_id)
            }
            _ => true,
        };
        let number_ok = match expected_type {
            "EPISODE" => {
                item.index_number
                    .is_none_or(|number| identity.episode_number == Some(number))
                    && item
                        .parent_index_number
                        .is_none_or(|number| identity.season_number == Some(number))
            }
            "SEASON" => item
                .index_number
                .is_none_or(|number| identity.season_number == Some(number)),
            _ => true,
        };
        year_ok && series_ok && number_ok
    });
    if title_matches.len() == 1 {
        return MatchOutcome {
            lux_item_id: title_matches.pop().and_then(|candidate_index| {
                index
                    .identities
                    .get(candidate_index)
                    .map(|identity| identity.id.clone())
            }),
            method: if expected_type == "EPISODE" {
                "EPISODE_KEY"
            } else {
                "TITLE_YEAR"
            },
            confidence: Some(if expected_type == "EPISODE" { 95 } else { 90 }),
            status: "MATCHED",
        };
    }
    if title_matches.len() > 1 {
        return MatchOutcome {
            lux_item_id: None,
            method: "CONFLICT",
            confidence: None,
            status: "CONFLICT",
        };
    }
    unmatched("no unique media match")
}

pub(super) fn unmatched(_reason: &str) -> MatchOutcome {
    MatchOutcome {
        lux_item_id: None,
        method: "UNMATCHED",
        confidence: None,
        status: "UNMATCHED",
    }
}

pub(super) fn migration_item_detail(
    item: &MigrationItem,
    outcome: &MatchOutcome,
    identity_index: &MigrationMediaIdentityIndex,
) -> serde_json::Value {
    let lux_identity = outcome
        .lux_item_id
        .as_deref()
        .and_then(|id| identity_index.by_id.get(id))
        .and_then(|index| identity_index.identities.get(*index));
    let lux_series_identity = lux_identity
        .and_then(|identity| identity.series_id.as_deref())
        .and_then(|series_id| identity_index.by_id.get(series_id))
        .and_then(|index| identity_index.identities.get(*index));

    json!({
        "sourceTitle": item.name,
        "sourceSeriesTitle": item.series_name,
        "sourceType": item.item_type,
        "productionYear": item.production_year,
        "luxTitle": lux_identity.map(|identity| identity.title.as_str()),
        "luxItemType": lux_identity.map(|identity| identity.item_type.as_str()),
        "luxSeriesTitle": lux_series_identity.map(|identity| identity.title.as_str()),
        "luxSeasonNumber": lux_identity.and_then(|identity| identity.season_number),
        "luxEpisodeNumber": lux_identity.and_then(|identity| identity.episode_number),
    })
}

pub(super) fn normalize_title(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|character| character.is_alphanumeric())
        .collect()
}

pub(super) fn migration_title_like_pattern(value: &str) -> String {
    let mut pattern = String::from("%");
    let mut in_run = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() {
            pattern.push(character);
            in_run = true;
        } else if in_run {
            pattern.push('%');
            in_run = false;
        }
    }
    if in_run {
        pattern.push('%');
    }
    pattern
}

pub(super) fn normalize_person_provider(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "tmdb" => "tmdb".to_owned(),
        "imdb" => "imdb".to_owned(),
        "tvdb" => "tvdb".to_owned(),
        value => value.to_owned(),
    }
}

pub(super) fn normalize_person_name(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn parse_emby_timestamp(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    OffsetDateTime::parse(trimmed, &Rfc3339)
        .or_else(|_| OffsetDateTime::parse(&format!("{trimmed}Z"), &Rfc3339))
        .ok()
        .map(|value| value.unix_timestamp())
}

pub(super) fn incoming_state(
    data: &MigrationUserData,
) -> Result<StoredItemState, EmbyMigrationServiceError> {
    let last_played_at = data
        .last_played_date
        .as_deref()
        .and_then(parse_emby_timestamp);
    Ok(StoredItemState {
        position_ticks: data.playback_position_ticks,
        is_played: data.played,
        is_favorite: data.is_favorite,
        play_count: data.play_count,
        last_played_at,
    })
}

pub(super) fn state_fields_for_migration(
    scope: &MigrationScope,
) -> EmbyMigrationUserItemStateFields {
    let mut fields = EmbyMigrationUserItemStateFields {
        position_ticks: false,
        is_played: false,
        is_favorite: false,
        play_count: false,
        last_played_at: false,
    };
    for filter in scope.selected_item_state_filters() {
        match filter {
            MigrationUserStateFilter::Played => {
                fields.is_played = true;
                fields.play_count = true;
                fields.last_played_at = true;
            }
            MigrationUserStateFilter::Favorite => fields.is_favorite = true,
            MigrationUserStateFilter::Resumable => fields.position_ticks = true,
        }
    }
    fields
}

pub(super) fn user_fields_for_migration(scope: &MigrationScope) -> Vec<&'static str> {
    let mut fields = vec!["id", "name"];
    if scope.user_profile {
        fields.extend([
            "hasPassword",
            "isDisabled",
            "enableRemoteAccess",
            "enableContentDownloading",
        ]);
    }
    if scope.library_access || scope.item_state {
        fields.extend(["enableAllFolders", "enabledFolders", "libraryFolders"]);
    }
    fields
}

pub(super) fn migration_merge_policy(value: &str) -> MigrationMergePolicy {
    match value {
        "OVERWRITE" => MigrationMergePolicy::Overwrite,
        "SKIP" => MigrationMergePolicy::Skip,
        _ => MigrationMergePolicy::Merge,
    }
}

pub(super) fn migration_scope_from_json(value: &str) -> MigrationScope {
    serde_json::from_str(value).unwrap_or_default()
}

pub(super) fn project_source_user_page(
    page: MigrationUserPage,
    offset: i64,
    limit: i64,
    search: Option<&str>,
) -> MigrationSourceUserPageView {
    let has_pagination = page.start_index.is_some()
        || page.total_record_count.is_some()
        || page.next_start_index.is_some();
    let (users, total) = if has_pagination {
        let total = page
            .total_record_count
            .unwrap_or_else(|| offset.saturating_add(page.items.len() as i64));
        (page.items, total)
    } else {
        // Legacy plugins ignore optional list bounds and return the complete
        // user list. Apply search and slicing locally for compatibility.
        let search_lower = search
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase);
        let filtered = page
            .items
            .into_iter()
            .filter(|user| {
                search_lower
                    .as_deref()
                    .is_none_or(|search| user.name.to_lowercase().contains(search))
            })
            .collect::<Vec<_>>();
        let total = filtered.len() as i64;
        let users = filtered
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect::<Vec<_>>();
        (users, total)
    };
    MigrationSourceUserPageView {
        users: users
            .into_iter()
            .map(MigrationSourceUserView::from)
            .collect(),
        total,
    }
}

pub(super) fn normalize_migration_scope(
    mut scope: MigrationScope,
) -> Result<MigrationScope, MigrationInputError> {
    if let Some(item_state_filters) = scope.item_state_filters.take() {
        let item_state_filters = normalize_item_state_filters(&item_state_filters);
        if scope.item_state && item_state_filters.is_empty() {
            return Err(MigrationInputError::NoSelectedItemStateFilters);
        }
        if !scope.item_state && !item_state_filters.is_empty() {
            return Err(MigrationInputError::InvalidIdentifier);
        }
        if scope.item_state {
            scope.item_state_filters = Some(item_state_filters);
        }
    }
    if !scope.has_selected_category() {
        return Err(MigrationInputError::NoSelectedMigrationScope);
    }
    if !scope.requires_target_libraries() {
        if let Some(target_library_ids) = scope.target_library_ids.take() {
            // Validate supplied IDs even though these scopes do not consume them, then discard
            // the redundant whitelist so job creation does not perform an unnecessary library
            // lookup or carry irrelevant state into execution.
            normalize_selected_library_ids(&target_library_ids)?;
        }
        return Ok(scope);
    }
    if let Some(target_library_ids) = scope.target_library_ids.take() {
        let target_library_ids = normalize_selected_library_ids(&target_library_ids)?;
        if target_library_ids.is_empty() {
            return Err(MigrationInputError::NoSelectedTargetLibraries);
        }
        scope.target_library_ids = Some(target_library_ids);
    } else {
        // Missing whitelist is the documented compatibility mode for old clients and jobs.
        scope.target_library_ids = None;
    }
    Ok(scope)
}

pub(super) fn normalize_item_state_filters(
    values: &[MigrationUserStateFilter],
) -> Vec<MigrationUserStateFilter> {
    MigrationUserStateFilter::ALL
        .into_iter()
        .filter(|filter| values.contains(filter))
        .collect()
}

pub(super) fn normalize_selected_user_ids(
    values: &[String],
) -> Result<Vec<String>, MigrationInputError> {
    let mut selected = Vec::with_capacity(values.len().min(MAX_SELECTED_USER_COUNT));
    let mut seen = HashSet::with_capacity(values.len());
    for value in values {
        let value = value.trim();
        if value.is_empty() {
            return Err(MigrationInputError::InvalidIdentifier);
        }
        if value.len() > 256
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(MigrationInputError::InvalidIdentifier);
        }
        if seen.insert(value.to_owned()) {
            selected.push(value.to_owned());
        }
        if selected.len() > MAX_SELECTED_USER_COUNT {
            return Err(MigrationInputError::InvalidIdentifier);
        }
    }
    if selected.is_empty() {
        return Err(MigrationInputError::NoSelectedUsers);
    }
    Ok(selected)
}

pub(super) fn normalize_selected_library_ids(
    values: &[String],
) -> Result<Vec<String>, MigrationInputError> {
    let mut selected = Vec::with_capacity(values.len().min(MAX_SELECTED_LIBRARY_COUNT));
    let mut seen = HashSet::with_capacity(values.len());
    for value in values {
        let value = value.trim();
        if value.is_empty()
            || value.len() > 256
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(MigrationInputError::InvalidIdentifier);
        }
        if seen.insert(value.to_owned()) {
            selected.push(value.to_owned());
        }
        if selected.len() > MAX_SELECTED_LIBRARY_COUNT {
            return Err(MigrationInputError::InvalidIdentifier);
        }
    }
    Ok(selected)
}

pub(super) fn select_migration_users(
    users: Vec<MigrationUser>,
    selected_user_ids_json: &str,
) -> Result<Vec<MigrationUser>, EmbyMigrationServiceError> {
    let selected_user_ids = selected_migration_user_ids(selected_user_ids_json)?;
    let users_by_id = users
        .into_iter()
        .map(|user| (user.id.clone(), user))
        .collect::<HashMap<_, _>>();
    selected_user_ids
        .iter()
        .map(|user_id| {
            users_by_id
                .get(user_id)
                .cloned()
                .ok_or(EmbyMigrationServiceError::InvalidState)
        })
        .collect()
}

pub(super) fn selected_migration_user_ids(
    selected_user_ids_json: &str,
) -> Result<Vec<String>, EmbyMigrationServiceError> {
    serde_json::from_str::<Vec<String>>(selected_user_ids_json)
        .map_err(|_| EmbyMigrationServiceError::InvalidState)
        .and_then(|ids| normalize_selected_user_ids(&ids).map_err(Into::into))
}

pub(super) fn hex_user_data_sha256(
    value: &MigrationUserData,
) -> Result<String, EmbyMigrationServiceError> {
    let bytes = serde_json::to_vec(value).map_err(|_| EmbyMigrationServiceError::InvalidState)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn hex_selected_item_state(
    value: &StoredItemState,
    fields: EmbyMigrationUserItemStateFields,
) -> Result<String, EmbyMigrationServiceError> {
    let bytes = serde_json::to_vec(&json!({
        "positionTicks": fields.position_ticks.then_some(value.position_ticks),
        "isPlayed": fields.is_played.then_some(value.is_played),
        "isFavorite": fields.is_favorite.then_some(value.is_favorite),
        "playCount": fields.play_count.then_some(value.play_count),
        "lastPlayedAt": fields.last_played_at.then_some(value.last_played_at),
    }))
    .map_err(|_| EmbyMigrationServiceError::InvalidState)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn merge_policy_name(policy: MigrationMergePolicy) -> &'static str {
    match policy {
        MigrationMergePolicy::Merge => "MERGE",
        MigrationMergePolicy::Overwrite => "OVERWRITE",
        MigrationMergePolicy::Skip => "SKIP",
    }
}

pub(super) fn history_capability_name(capability: HistoryCapability) -> &'static str {
    match capability {
        HistoryCapability::ItemState => "ITEM_STATE",
        HistoryCapability::EventHistory => "EVENT_HISTORY",
    }
}
