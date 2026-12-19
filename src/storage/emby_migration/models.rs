#[cfg(test)]
use super::StoredUserItemState;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationJob {
    pub id: String,
    pub plugin_id: String,
    pub created_by_user_id: String,
    pub source_label: String,
    pub source_base_url: String,
    pub secret_ref: String,
    pub status: String,
    pub phase: String,
    pub dry_run: bool,
    pub merge_policy: String,
    pub scope_json: String,
    pub emby_user_ids_json: String,
    pub history_capability: String,
    pub cursor_json: String,
    pub processed_count: i64,
    pub total_count: i64,
    pub matched_count: i64,
    pub skipped_count: i64,
    pub failed_count: i64,
    pub cancel_requested: bool,
    pub error: Option<String>,
}

pub(crate) struct NewEmbyMigrationJob<'a> {
    pub id: &'a str,
    pub created_by_user_id: &'a str,
    pub source_label: &'a str,
    pub source_base_url: &'a str,
    pub secret_ref: &'a str,
    pub dry_run: bool,
    pub merge_policy: &'a str,
    pub scope_json: &'a str,
    pub emby_user_ids_json: &'a str,
}

pub(crate) struct EmbyMigrationJobProgress<'a> {
    pub id: &'a str,
    pub cursor_json: &'a str,
    pub processed_count: i64,
    pub total_count: i64,
    pub matched_count: i64,
    pub skipped_count: i64,
    pub failed_count: i64,
}

/// The complete, atomically committed result of one bounded Emby item-state page.
///
/// Keeping every page output in this one value makes it impossible for callers to advance the
/// durable cursor without also supplying the reports, state writes, import records and
/// deduplication markers that describe that source page.
pub(crate) struct EmbyMigrationItemPageBatch<'a> {
    pub job_id: &'a str,
    pub merge_policy: &'a str,
    pub state_fields: EmbyMigrationUserItemStateFields,
    pub item_matches: &'a [EmbyMigrationItemMatchBatch],
    pub states: &'a [EmbyMigrationUserItemStateBatch],
    pub import_records: &'a [EmbyMigrationImportRecordBatch],
    pub handled_items: &'a [EmbyMigrationHandledItemBatch],
    pub progress: EmbyMigrationJobProgress<'a>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationUserLink {
    pub job_id: String,
    pub emby_user_id: String,
    pub emby_username: String,
    pub lux_user_id: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationSource {
    pub source_base_url: String,
    pub secret_ref: String,
    pub source_label: String,
    pub history_capability: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationUserBinding {
    pub lux_user_id: String,
    pub source_base_url: String,
    pub secret_ref: Option<String>,
    pub emby_user_id: String,
    pub emby_username: String,
    pub password_pending: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredPlaybackHistoryEvent {
    pub id: String,
    pub user_id: String,
    pub item_id: String,
    pub event_type: String,
    pub position_ticks: i64,
    pub duration_ticks: Option<i64>,
    pub occurred_at: i64,
    pub source: String,
    pub source_event_key: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationItemMatch {
    pub job_id: String,
    pub emby_item_id: String,
    pub emby_item_type: String,
    pub lux_item_id: Option<String>,
    pub match_method: String,
    pub confidence: Option<i64>,
    pub status: String,
    pub detail_json: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationPersonFavorite {
    pub job_id: String,
    pub emby_user_id: String,
    pub emby_person_id: String,
    pub emby_person_name: String,
    pub lux_user_id: Option<String>,
    pub lux_person_id: Option<String>,
    pub provider_ids_json: String,
    pub match_method: String,
    pub confidence: Option<i64>,
    pub status: String,
    pub state_hash: String,
    pub detail_json: String,
    pub error: Option<String>,
}

#[cfg(test)]
pub(crate) struct NewEmbyMigrationPersonFavorite<'a> {
    pub job_id: &'a str,
    pub emby_user_id: &'a str,
    pub emby_person_id: &'a str,
    pub emby_person_name: &'a str,
    pub lux_user_id: Option<&'a str>,
    pub lux_person_id: Option<&'a str>,
    pub provider_ids_json: &'a str,
    pub match_method: &'a str,
    pub confidence: Option<i64>,
    pub status: &'a str,
    pub state_hash: &'a str,
    pub detail_json: &'a str,
    pub error: Option<&'a str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyMigrationImportRecord {
    pub job_id: String,
    pub emby_user_id: String,
    pub emby_item_id: String,
    pub lux_user_id: String,
    pub lux_item_id: String,
    pub state_hash: String,
    pub status: String,
    pub error: Option<String>,
}

#[cfg(test)]
pub(crate) struct NewImportedUserItemState<'a> {
    pub user_id: &'a str,
    pub item_id: &'a str,
    pub position_ticks: i64,
    pub is_played: bool,
    pub is_favorite: bool,
    pub play_count: i64,
    pub last_played_at: Option<i64>,
}

#[derive(Clone, Debug)]
pub(crate) struct EmbyMigrationItemMatchBatch {
    pub emby_item_id: String,
    pub emby_item_type: String,
    pub lux_item_id: Option<String>,
    pub match_method: String,
    pub confidence: Option<i64>,
    pub status: String,
    pub detail_json: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EmbyMigrationUserItemStateBatch {
    pub user_id: String,
    pub item_id: String,
    pub position_ticks: i64,
    pub is_played: bool,
    pub is_favorite: bool,
    pub play_count: i64,
    pub last_played_at: Option<i64>,
}

/// Identifies the user-item state columns that a migration scope may change.
///
/// An Emby response contains a complete `UserData` object even when the job
/// requested one state category. The mask prevents non-selected values from
/// changing an existing Lux state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EmbyMigrationUserItemStateFields {
    pub position_ticks: bool,
    pub is_played: bool,
    pub is_favorite: bool,
    pub play_count: bool,
    pub last_played_at: bool,
}

impl EmbyMigrationUserItemStateFields {
    #[cfg(test)]
    pub const fn all() -> Self {
        Self {
            position_ticks: true,
            is_played: true,
            is_favorite: true,
            play_count: true,
            last_played_at: true,
        }
    }

    #[cfg(test)]
    pub const fn favorite_only() -> Self {
        Self {
            position_ticks: false,
            is_played: false,
            is_favorite: true,
            play_count: false,
            last_played_at: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EmbyMigrationImportRecordBatch {
    pub emby_user_id: String,
    pub emby_item_id: String,
    pub lux_user_id: String,
    pub lux_item_id: String,
    pub state_hash: String,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct EmbyMigrationHandledItemBatch {
    pub emby_user_id: String,
    pub emby_item_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct EmbyMigrationPersonFavoriteBatch {
    pub emby_user_id: String,
    pub emby_person_id: String,
    pub emby_person_name: String,
    pub lux_user_id: Option<String>,
    pub lux_person_id: Option<String>,
    pub provider_ids_json: String,
    pub match_method: String,
    pub confidence: Option<i64>,
    pub status: String,
    pub state_hash: String,
    pub detail_json: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct EmbyMigrationPersonFavoriteStateBatch {
    pub user_id: String,
    pub person_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredMigrationMediaIdentity {
    pub id: String,
    pub library_id: String,
    pub item_type: String,
    pub title: String,
    pub production_year: Option<i64>,
    pub provider_ids_json: Option<String>,
    pub series_id: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
}

/// Exact lookup keys extracted from one bounded Emby page.  Keeping the query
/// shape in storage avoids leaking application DTOs across the persistence
/// boundary while allowing the provider index to remain parameterized.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct MigrationMediaIdentityLookup {
    pub item_type: String,
    pub title: String,
    pub title_pattern: String,
    pub production_year: Option<i64>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub provider_ids: Vec<(String, String)>,
}

/// Exact person keys extracted from one bounded Emby favorites page. Provider
/// IDs and normalized names are resolved in batches so the migration runner
/// never needs to materialize the complete people identity table.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct MigrationPersonIdentityLookup {
    pub normalized_name: String,
    pub provider_ids: Vec<(String, String)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredMigrationPersonIdentity {
    pub id: String,
    pub display_name: String,
    pub provider: Option<String>,
    pub provider_id: Option<String>,
}

/// Row of `find_emby_migration_source`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationSourceRow {
    source_base_url: String,
    secret_ref: String,
    source_label: String,
    history_capability: String,
}

impl From<EmbyMigrationSourceRow> for StoredEmbyMigrationSource {
    fn from(row: EmbyMigrationSourceRow) -> Self {
        Self {
            source_base_url: row.source_base_url,
            secret_ref: row.secret_ref,
            source_label: row.source_label,
            history_capability: row.history_capability,
        }
    }
}

/// Row of `find_emby_migration_user_binding_by_username`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationUserBindingRow {
    lux_user_id: String,
    source_base_url: String,
    secret_ref: Option<String>,
    emby_user_id: String,
    emby_username: String,
    password_pending: i64,
}

impl From<EmbyMigrationUserBindingRow> for StoredEmbyMigrationUserBinding {
    fn from(row: EmbyMigrationUserBindingRow) -> Self {
        Self {
            lux_user_id: row.lux_user_id,
            source_base_url: row.source_base_url,
            secret_ref: row.secret_ref,
            emby_user_id: row.emby_user_id,
            emby_username: row.emby_username,
            password_pending: row.password_pending != 0,
        }
    }
}

/// Row of `list_emby_migration_user_links`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationUserLinkRow {
    job_id: String,
    emby_user_id: String,
    emby_username: String,
    lux_user_id: Option<String>,
    status: String,
    error: Option<String>,
}

impl From<EmbyMigrationUserLinkRow> for StoredEmbyMigrationUserLink {
    fn from(row: EmbyMigrationUserLinkRow) -> Self {
        Self {
            job_id: row.job_id,
            emby_user_id: row.emby_user_id,
            emby_username: row.emby_username,
            lux_user_id: row.lux_user_id,
            status: row.status,
            error: row.error,
        }
    }
}

/// Row of `find_emby_migration_job` and `list_emby_migration_jobs`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationJobRow {
    id: String,
    plugin_id: String,
    created_by_user_id: String,
    source_label: String,
    source_base_url: String,
    secret_ref: String,
    status: String,
    phase: String,
    dry_run: i64,
    merge_policy: String,
    scope_json: String,
    emby_user_ids_json: String,
    history_capability: String,
    cursor_json: String,
    processed_count: i64,
    total_count: i64,
    matched_count: i64,
    skipped_count: i64,
    failed_count: i64,
    cancel_requested: i64,
    error: Option<String>,
}

impl From<EmbyMigrationJobRow> for StoredEmbyMigrationJob {
    fn from(row: EmbyMigrationJobRow) -> Self {
        Self {
            id: row.id,
            plugin_id: row.plugin_id,
            created_by_user_id: row.created_by_user_id,
            source_label: row.source_label,
            source_base_url: row.source_base_url,
            secret_ref: row.secret_ref,
            status: row.status,
            phase: row.phase,
            dry_run: row.dry_run != 0,
            merge_policy: row.merge_policy,
            scope_json: row.scope_json,
            emby_user_ids_json: row.emby_user_ids_json,
            history_capability: row.history_capability,
            cursor_json: row.cursor_json,
            processed_count: row.processed_count,
            total_count: row.total_count,
            matched_count: row.matched_count,
            skipped_count: row.skipped_count,
            failed_count: row.failed_count,
            cancel_requested: row.cancel_requested != 0,
            error: row.error,
        }
    }
}

/// Shared media-item identity columns of the candidate queries in
/// `list_migration_media_identity_candidates_filtered`.
#[derive(sqlx::FromRow)]
pub(super) struct MigrationMediaIdentityRow {
    id: String,
    item_type: String,
    title: String,
    production_year: Option<i64>,
    provider_ids_json: Option<String>,
    series_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    library_id: String,
}

impl From<MigrationMediaIdentityRow> for StoredMigrationMediaIdentity {
    fn from(row: MigrationMediaIdentityRow) -> Self {
        Self {
            id: row.id,
            library_id: row.library_id,
            item_type: row.item_type,
            title: row.title,
            production_year: row.production_year,
            provider_ids_json: row.provider_ids_json,
            series_id: row.series_id,
            season_number: row.season_number,
            episode_number: row.episode_number,
        }
    }
}

/// Row of the exact-sort-title candidate query; it also selects `sort_title`
/// because the caller re-verifies the fuzzy title match in Rust.
#[derive(sqlx::FromRow)]
pub(super) struct MigrationMediaIdentityTitleRow {
    id: String,
    pub(super) item_type: String,
    title: String,
    pub(super) sort_title: String,
    pub(super) production_year: Option<i64>,
    provider_ids_json: Option<String>,
    series_id: Option<String>,
    pub(super) season_number: Option<i64>,
    pub(super) episode_number: Option<i64>,
    library_id: String,
}

impl From<MigrationMediaIdentityTitleRow> for StoredMigrationMediaIdentity {
    fn from(row: MigrationMediaIdentityTitleRow) -> Self {
        Self {
            id: row.id,
            library_id: row.library_id,
            item_type: row.item_type,
            title: row.title,
            production_year: row.production_year,
            provider_ids_json: row.provider_ids_json,
            series_id: row.series_id,
            season_number: row.season_number,
            episode_number: row.episode_number,
        }
    }
}

/// Row of the provider-ID candidate query. It carries the joined provider
/// columns so one row can both key the provider index and build the identity.
#[derive(sqlx::FromRow)]
pub(super) struct MigrationMediaIdentityProviderRow {
    id: String,
    item_type: String,
    title: String,
    production_year: Option<i64>,
    provider_ids_json: Option<String>,
    series_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    library_id: String,
    provider: String,
    provider_id: String,
}

impl MigrationMediaIdentityProviderRow {
    /// Splits the joined row into the provider index key and the identity it
    /// belongs to, keeping the column-to-field mapping in one place.
    pub(super) fn into_provider_candidate(
        self,
    ) -> ((String, String, String), StoredMigrationMediaIdentity) {
        let key = (
            self.item_type.clone(),
            self.provider.clone(),
            self.provider_id.clone(),
        );
        let identity = StoredMigrationMediaIdentity {
            id: self.id,
            library_id: self.library_id,
            item_type: self.item_type,
            title: self.title,
            production_year: self.production_year,
            provider_ids_json: self.provider_ids_json,
            series_id: self.series_id,
            season_number: self.season_number,
            episode_number: self.episode_number,
        };
        (key, identity)
    }
}

/// Row of the provider-identity candidate query in
/// `list_migration_person_identity_candidates`.
#[derive(sqlx::FromRow)]
pub(super) struct MigrationPersonIdentityProviderRow {
    id: String,
    display_name: String,
    pub(super) provider: String,
    pub(super) provider_id: String,
}

impl From<MigrationPersonIdentityProviderRow> for StoredMigrationPersonIdentity {
    fn from(row: MigrationPersonIdentityProviderRow) -> Self {
        Self {
            id: row.id,
            display_name: row.display_name,
            provider: Some(row.provider),
            provider_id: Some(row.provider_id),
        }
    }
}

/// Row of the normalized-name candidate query in
/// `list_migration_person_identity_candidates`.
#[derive(sqlx::FromRow)]
pub(super) struct MigrationPersonIdentityNameRow {
    id: String,
    display_name: String,
}

impl From<MigrationPersonIdentityNameRow> for StoredMigrationPersonIdentity {
    fn from(row: MigrationPersonIdentityNameRow) -> Self {
        Self {
            id: row.id,
            display_name: row.display_name,
            provider: None,
            provider_id: None,
        }
    }
}

/// Row of `list_emby_migration_item_matches`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationItemMatchRow {
    job_id: String,
    emby_item_id: String,
    emby_item_type: String,
    lux_item_id: Option<String>,
    match_method: String,
    confidence: Option<i64>,
    status: String,
    detail_json: String,
}

impl From<EmbyMigrationItemMatchRow> for StoredEmbyMigrationItemMatch {
    fn from(row: EmbyMigrationItemMatchRow) -> Self {
        Self {
            job_id: row.job_id,
            emby_item_id: row.emby_item_id,
            emby_item_type: row.emby_item_type,
            lux_item_id: row.lux_item_id,
            match_method: row.match_method,
            confidence: row.confidence,
            status: row.status,
            detail_json: row.detail_json,
        }
    }
}

/// Row of `list_emby_migration_person_favorites`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationPersonFavoriteRow {
    job_id: String,
    emby_user_id: String,
    emby_person_id: String,
    emby_person_name: String,
    lux_user_id: Option<String>,
    lux_person_id: Option<String>,
    provider_ids_json: String,
    match_method: String,
    confidence: Option<i64>,
    status: String,
    state_hash: String,
    detail_json: String,
    error: Option<String>,
}

impl From<EmbyMigrationPersonFavoriteRow> for StoredEmbyMigrationPersonFavorite {
    fn from(row: EmbyMigrationPersonFavoriteRow) -> Self {
        Self {
            job_id: row.job_id,
            emby_user_id: row.emby_user_id,
            emby_person_id: row.emby_person_id,
            emby_person_name: row.emby_person_name,
            lux_user_id: row.lux_user_id,
            lux_person_id: row.lux_person_id,
            provider_ids_json: row.provider_ids_json,
            match_method: row.match_method,
            confidence: row.confidence,
            status: row.status,
            state_hash: row.state_hash,
            detail_json: row.detail_json,
            error: row.error,
        }
    }
}

/// Row of `list_emby_migration_import_records`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyMigrationImportRecordRow {
    job_id: String,
    emby_user_id: String,
    emby_item_id: String,
    lux_user_id: String,
    lux_item_id: String,
    state_hash: String,
    status: String,
    error: Option<String>,
}

impl From<EmbyMigrationImportRecordRow> for StoredEmbyMigrationImportRecord {
    fn from(row: EmbyMigrationImportRecordRow) -> Self {
        Self {
            job_id: row.job_id,
            emby_user_id: row.emby_user_id,
            emby_item_id: row.emby_item_id,
            lux_user_id: row.lux_user_id,
            lux_item_id: row.lux_item_id,
            state_hash: row.state_hash,
            status: row.status,
            error: row.error,
        }
    }
}

/// Row of `find_user_item_state_for_migration`; the three `0`/`1` columns keep
/// their integer type so the boolean conversion stays where it was.
#[cfg(test)]
#[derive(sqlx::FromRow)]
pub(super) struct MigrationUserItemStateRow {
    position_ticks: i64,
    is_played: i64,
    is_favorite: i64,
    hide_from_resume: i64,
    play_count: i64,
    last_played_at: Option<i64>,
    version: i64,
}

#[cfg(test)]
impl From<MigrationUserItemStateRow> for StoredUserItemState {
    fn from(row: MigrationUserItemStateRow) -> Self {
        Self {
            position_ticks: row.position_ticks,
            is_played: row.is_played != 0,
            is_favorite: row.is_favorite != 0,
            hide_from_resume: row.hide_from_resume != 0,
            play_count: row.play_count,
            last_played_at: row.last_played_at,
            version: row.version,
        }
    }
}

/// Row of `list_playback_history_events`.
#[derive(sqlx::FromRow)]
pub(super) struct PlaybackHistoryEventRow {
    id: String,
    user_id: String,
    item_id: String,
    event_type: String,
    position_ticks: i64,
    duration_ticks: Option<i64>,
    occurred_at: i64,
    source: String,
    source_event_key: String,
}

impl From<PlaybackHistoryEventRow> for StoredPlaybackHistoryEvent {
    fn from(row: PlaybackHistoryEventRow) -> Self {
        Self {
            id: row.id,
            user_id: row.user_id,
            item_id: row.item_id,
            event_type: row.event_type,
            position_ticks: row.position_ticks,
            duration_ticks: row.duration_ticks,
            occurred_at: row.occurred_at,
            source: row.source,
            source_event_key: row.source_event_key,
        }
    }
}
