use super::*;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateMigrationRequest {
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub merge_policy: MigrationMergePolicy,
    #[serde(default)]
    pub scope: MigrationScope,
    pub emby_user_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationJobView {
    pub id: String,
    pub source_label: String,
    pub source_base_url: String,
    pub status: String,
    pub phase: String,
    pub dry_run: bool,
    pub merge_policy: String,
    pub scope: MigrationScope,
    pub history_capability: String,
    pub processed_count: i64,
    pub total_count: i64,
    pub matched_count: i64,
    pub skipped_count: i64,
    pub failed_count: i64,
    pub cancel_requested: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MigrationJobPageView {
    pub jobs: Vec<MigrationJobView>,
    pub total: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationUserLinkView {
    pub job_id: String,
    pub emby_user_id: String,
    pub emby_username: String,
    pub lux_user_id: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationSourceUserView {
    pub id: String,
    pub name: String,
    pub is_disabled: bool,
    pub is_administrator: bool,
}

impl From<MigrationUser> for MigrationSourceUserView {
    fn from(user: MigrationUser) -> Self {
        Self {
            id: user.id,
            name: user.name,
            is_disabled: user.is_disabled,
            is_administrator: user.is_administrator,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationSourceUserPageView {
    pub users: Vec<MigrationSourceUserView>,
    pub total: i64,
}

impl From<StoredEmbyMigrationUserLink> for MigrationUserLinkView {
    fn from(link: StoredEmbyMigrationUserLink) -> Self {
        Self {
            job_id: link.job_id,
            emby_user_id: link.emby_user_id,
            emby_username: link.emby_username,
            lux_user_id: link.lux_user_id,
            status: link.status,
            error: link.error,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationItemMatchView {
    pub job_id: String,
    pub emby_item_id: String,
    pub emby_item_type: String,
    pub lux_item_id: Option<String>,
    pub match_method: String,
    pub confidence: Option<i64>,
    pub status: String,
    pub detail: serde_json::Value,
}

impl From<StoredEmbyMigrationItemMatch> for MigrationItemMatchView {
    fn from(item: StoredEmbyMigrationItemMatch) -> Self {
        Self {
            job_id: item.job_id,
            emby_item_id: item.emby_item_id,
            emby_item_type: item.emby_item_type,
            lux_item_id: item.lux_item_id,
            match_method: item.match_method,
            confidence: item.confidence,
            status: item.status,
            detail: serde_json::from_str(&item.detail_json).unwrap_or_else(|_| json!({})),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationImportRecordView {
    pub job_id: String,
    pub emby_user_id: String,
    pub emby_item_id: String,
    pub lux_user_id: String,
    pub lux_item_id: String,
    pub state_hash: String,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPersonFavoriteView {
    pub job_id: String,
    pub emby_user_id: String,
    pub emby_person_id: String,
    pub emby_person_name: String,
    pub lux_user_id: Option<String>,
    pub lux_person_id: Option<String>,
    pub provider_ids: serde_json::Value,
    pub match_method: String,
    pub confidence: Option<i64>,
    pub status: String,
    pub state_hash: String,
    pub detail: serde_json::Value,
    pub error: Option<String>,
}

impl From<StoredEmbyMigrationPersonFavorite> for MigrationPersonFavoriteView {
    fn from(record: StoredEmbyMigrationPersonFavorite) -> Self {
        Self {
            job_id: record.job_id,
            emby_user_id: record.emby_user_id,
            emby_person_id: record.emby_person_id,
            emby_person_name: record.emby_person_name,
            lux_user_id: record.lux_user_id,
            lux_person_id: record.lux_person_id,
            provider_ids: serde_json::from_str(&record.provider_ids_json)
                .unwrap_or_else(|_| json!({})),
            match_method: record.match_method,
            confidence: record.confidence,
            status: record.status,
            state_hash: record.state_hash,
            detail: serde_json::from_str(&record.detail_json).unwrap_or_else(|_| json!({})),
            error: record.error,
        }
    }
}

impl From<StoredEmbyMigrationImportRecord> for MigrationImportRecordView {
    fn from(record: StoredEmbyMigrationImportRecord) -> Self {
        Self {
            job_id: record.job_id,
            emby_user_id: record.emby_user_id,
            emby_item_id: record.emby_item_id,
            lux_user_id: record.lux_user_id,
            lux_item_id: record.lux_item_id,
            state_hash: record.state_hash,
            status: record.status,
            error: record.error,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackHistoryEventView {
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

impl From<StoredPlaybackHistoryEvent> for PlaybackHistoryEventView {
    fn from(event: StoredPlaybackHistoryEvent) -> Self {
        Self {
            id: event.id,
            user_id: event.user_id,
            item_id: event.item_id,
            event_type: event.event_type,
            position_ticks: event.position_ticks,
            duration_ticks: event.duration_ticks,
            occurred_at: event.occurred_at,
            source: event.source,
            source_event_key: event.source_event_key,
        }
    }
}

impl From<StoredEmbyMigrationJob> for MigrationJobView {
    fn from(job: StoredEmbyMigrationJob) -> Self {
        Self {
            id: job.id,
            source_label: job.source_label,
            source_base_url: job.source_base_url,
            status: job.status,
            phase: job.phase,
            dry_run: job.dry_run,
            merge_policy: job.merge_policy,
            scope: migration_scope_from_json(&job.scope_json),
            history_capability: job.history_capability,
            processed_count: job.processed_count,
            total_count: job.total_count,
            matched_count: job.matched_count,
            skipped_count: job.skipped_count,
            failed_count: job.failed_count,
            cancel_requested: job.cancel_requested,
            error: job.error,
        }
    }
}

#[derive(Debug)]
pub enum EmbyMigrationServiceError {
    InvalidInput(MigrationInputError),
    Plugin(PluginServiceError),
    Storage(StorageError),
    User(UserStoreError),
    Io(std::io::Error),
    NotFound,
    InvalidState,
    AlreadyActive,
}

impl fmt::Display for EmbyMigrationServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(error) => error.fmt(formatter),
            Self::Plugin(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
            Self::User(error) => error.fmt(formatter),
            Self::Io(error) => write!(formatter, "migration secret storage failed: {error}"),
            Self::NotFound => formatter.write_str("migration job not found"),
            Self::InvalidState => formatter.write_str("migration job is not resumable"),
            Self::AlreadyActive => formatter.write_str("an Emby migration job is already active"),
        }
    }
}

impl std::error::Error for EmbyMigrationServiceError {}

impl From<MigrationInputError> for EmbyMigrationServiceError {
    fn from(error: MigrationInputError) -> Self {
        Self::InvalidInput(error)
    }
}

impl From<PluginServiceError> for EmbyMigrationServiceError {
    fn from(error: PluginServiceError) -> Self {
        Self::Plugin(error)
    }
}

impl From<StorageError> for EmbyMigrationServiceError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<UserStoreError> for EmbyMigrationServiceError {
    fn from(error: UserStoreError) -> Self {
        Self::User(error)
    }
}

impl From<std::io::Error> for EmbyMigrationServiceError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
