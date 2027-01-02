use super::*;
use crate::storage::repository::{stored_admin_user_list_item, stored_user};
use crate::storage::sql_helpers::{DEFAULT_SQL_IN_CHUNK_SIZE, SqlWhereBuilder, UsersRepo};
use crate::storage::{
    ApplyUserPermissionPreset, NewStoredUserPermissions, StoredEmbyLoginSessionSummary,
    UserPermissionCopyGroups, UserPermissionCopyResult, UserPermissionCopySnapshot,
    UserPlaybackPolicy,
};

use std::time::{Duration, Instant};
use uuid::Uuid;

const USER_ACTIVITY_RETENTION_MAX_BATCH_SIZE: i64 = 1_000;

const SQLITE_USER_UPDATE_RETRY_DELAY: Duration = Duration::from_millis(50);
const SQLITE_USER_UPDATE_RETRY_WINDOW: Duration = Duration::from_secs(5);
const DEFAULT_USER_DELETION_GRACE_DAYS: i64 = 7;
const MAX_USER_DELETION_GRACE_DAYS: i64 = 3_650;
const DEFAULT_USER_ACTIVITY_RETENTION_DAYS: i64 = 7;
/// The dashboard feed only looks this far back, so neither category query can scan the whole index.
pub(super) const DASHBOARD_ACTIVITY_WINDOW_SECONDS: i64 = 30 * 24 * 60 * 60;
const MAX_USER_ACTIVITY_RETENTION_DAYS: i64 = 3_650;
const SECONDS_PER_DAY: i64 = 86_400;
const MAX_USER_CONTENT_RESTRICTION_TAGS: usize = 100;
const MAX_PERMISSION_COPY_USER_IDS: usize = 101;
const PERMISSION_COPY_LIBRARY_QUERY_CHUNK_SIZE: usize = 500;
const INITIAL_USER_BOOTSTRAP_LOCK_POSTGRES_SQL: &str =
    "SELECT pg_advisory_xact_lock(7815284569254167668)";
const USER_MANAGER_INVARIANT_LOCK_POSTGRES_SQL: &str =
    "SELECT pg_advisory_xact_lock(7815284569254167669)";

fn normalize_user_deletion_grace_days(value: Option<String>) -> i64 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|days| (1..=MAX_USER_DELETION_GRACE_DAYS).contains(days))
        .unwrap_or(DEFAULT_USER_DELETION_GRACE_DAYS)
}

fn normalize_user_activity_retention_days(value: Option<String>) -> i64 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|days| (1..=MAX_USER_ACTIVITY_RETENTION_DAYS).contains(days))
        .unwrap_or(DEFAULT_USER_ACTIVITY_RETENTION_DAYS)
}

fn normalize_user_content_restriction_tags(tags: &[String]) -> Result<Vec<String>, StorageError> {
    if tags.len() > MAX_USER_CONTENT_RESTRICTION_TAGS {
        return Err(StorageError::Conflict(
            "too many user content restriction tags".to_owned(),
        ));
    }
    let mut seen = HashSet::with_capacity(tags.len());
    let mut normalized = Vec::with_capacity(tags.len());
    for tag in tags {
        let tag = tag.trim();
        if tag.chars().count() > 128 {
            return Err(StorageError::Conflict(
                "user content restriction tag length is invalid".to_owned(),
            ));
        }
        let tag = tag.to_lowercase();
        let tag_length = tag.chars().count();
        if !(1..=128).contains(&tag_length) {
            return Err(StorageError::Conflict(
                "user content restriction tag length is invalid".to_owned(),
            ));
        }
        if !seen.insert(tag.clone()) {
            return Err(StorageError::Conflict(
                "duplicate user content restriction tag".to_owned(),
            ));
        }
        normalized.push(tag);
    }
    normalized.sort_unstable();
    Ok(normalized)
}

/// Upper bound for an unpaginated user-directory listing.
const MAX_USER_DIRECTORY_ENTRIES: i64 = 1000;

/// Typed projection of `user_item_state`; the flags are integers in both backends.
#[derive(sqlx::FromRow)]
struct UserItemStateRow {
    item_id: String,
    position_ticks: i64,
    is_played: i64,
    is_favorite: i64,
    hide_from_resume: i64,
    play_count: i64,
    last_played_at: Option<i64>,
    version: i64,
}

/// Typed projection of the content-restriction join; `allow_unrated` is an integer flag.
#[derive(sqlx::FromRow)]
struct UserContentRestrictionRow {
    rating_system: String,
    maximum_rating: Option<String>,
    allow_unrated: i64,
    version: i64,
    updated_at: i64,
    tag_kind: Option<String>,
    tag: Option<String>,
}

impl UserItemStateRow {
    fn into_state(self) -> StoredUserItemState {
        StoredUserItemState {
            position_ticks: self.position_ticks,
            is_played: self.is_played != 0,
            is_favorite: self.is_favorite != 0,
            hide_from_resume: self.hide_from_resume != 0,
            play_count: self.play_count,
            last_played_at: self.last_played_at,
            version: self.version,
        }
    }
}

/// Permission and deletion flags of one managed account; the flags are integers in both backends.
#[derive(sqlx::FromRow)]
struct UserPermissionStateRow {
    is_disabled: i64,
    disabled_reason: String,
    can_manage_server: i64,
    deleted_at: Option<i64>,
}

/// The manager flags needed before a hard delete; deletion state is filtered by the caller's SQL.
#[derive(sqlx::FromRow)]
struct UserManagerStateRow {
    is_disabled: i64,
    can_manage_server: i64,
}

/// Typed projection of `users` playback policy; the flags are integers in both backends.
#[derive(sqlx::FromRow)]
struct UserPlaybackPolicyRow {
    can_play: i64,
    max_simultaneous_playbacks: i64,
    allow_remux: i64,
    allow_audio_transcode: i64,
    allow_video_transcode: i64,
}

impl UserPlaybackPolicyRow {
    fn into_policy(self) -> UserPlaybackPolicy {
        UserPlaybackPolicy {
            can_play: self.can_play != 0,
            max_simultaneous_playbacks: self.max_simultaneous_playbacks,
            allow_remux: self.allow_remux != 0,
            allow_audio_transcode: self.allow_audio_transcode != 0,
            allow_video_transcode: self.allow_video_transcode != 0,
        }
    }
}

/// Typed projection of `user_permission_preset_sources`, including the owning user id.
#[derive(sqlx::FromRow)]
struct UserPermissionPresetSourceRow {
    user_id: String,
    preset_id: String,
    preset_name: String,
    preset_version: i64,
    applied_at: i64,
}

impl UserPermissionPresetSourceRow {
    fn into_source(self) -> StoredUserPermissionPresetSource {
        StoredUserPermissionPresetSource {
            preset_id: self.preset_id,
            preset_name: self.preset_name,
            preset_version: self.preset_version,
            applied_at: self.applied_at,
        }
    }
}

/// Minimal user projection used to resolve display names by id.
#[derive(sqlx::FromRow)]
struct UserDisplayNameRow {
    id: String,
    display_name: String,
}

/// Minimal user projection used to resolve normalized usernames by id.
#[derive(sqlx::FromRow)]
struct UserIdUsernameRow {
    id: String,
    username_normalized: String,
}

/// Typed projection of `installed_plugins`; the enabled flag is an integer in both backends.
#[derive(sqlx::FromRow)]
struct PluginInstallationStatusRow {
    plugin_id: String,
    is_enabled: i64,
}

/// Newest successful logins for the dashboard activity feed inside the dashboard window.
pub(super) const ACTIVITY_FEED_LOGIN_SQL: &str = "SELECT id, user_id, actor_user_id, event_type,
            target_type, target_id, metadata_json, occurred_at
     FROM user_activity_events
     WHERE event_type = 'AUTH_LOGIN' AND occurred_at >= ?
     ORDER BY occurred_at DESC, id DESC
     LIMIT ?";

/// Newest playback state changes for the dashboard activity feed inside the dashboard window.
pub(super) const ACTIVITY_FEED_PLAYBACK_SQL: &str = "SELECT id, user_id, actor_user_id, event_type,
            target_type, target_id, metadata_json, occurred_at
     FROM user_activity_events
     WHERE event_type IN ('PLAYBACK_STARTED', 'PLAYBACK_PAUSED', 'PLAYBACK_STOPPED')
       AND occurred_at >= ?
     ORDER BY occurred_at DESC, id DESC
     LIMIT ?";

/// Typed projection of `user_emby_configuration`.
#[derive(sqlx::FromRow)]
struct UserEmbyConfigurationRow {
    user_id: String,
    configuration_json: String,
}

/// Typed projection of `user_library_order`.
#[derive(sqlx::FromRow)]
struct UserLibraryOrderRow {
    user_id: String,
    library_id: String,
}

/// Typed projection of `user_library_order_preferences`; the flag is an integer in both backends.
#[derive(sqlx::FromRow)]
struct UserAdminLibraryOrderFlagRow {
    user_id: String,
    use_admin_library_order: i64,
}

/// Typed projection of the `user_library_access` join.
#[derive(sqlx::FromRow)]
struct UserLibraryAccessRow {
    user_id: String,
    library_id: String,
}

/// Typed projection of one `user_devices` page row; the login flag is an integer in both backends.
#[derive(sqlx::FromRow)]
struct UserDeviceRow {
    device_id: String,
    device_name: Option<String>,
    device_type: Option<String>,
    client_name: String,
    client_version: Option<String>,
    first_seen_at: i64,
    last_seen_at: i64,
    last_remote_ip: Option<String>,
    has_active_login: i64,
}

impl UserDeviceRow {
    fn into_device(self) -> StoredUserDevice {
        StoredUserDevice {
            device_id: self.device_id,
            has_active_login: self.has_active_login != 0,
            device_name: self.device_name,
            device_type: self.device_type,
            client_name: self.client_name,
            client_version: self.client_version,
            first_seen_at: self.first_seen_at,
            last_seen_at: self.last_seen_at,
            last_remote_ip: self.last_remote_ip,
        }
    }
}

/// Typed projection of one server-wide `user_devices` row joined with its owner.
#[derive(sqlx::FromRow)]
struct AdminDeviceRow {
    device_id: String,
    user_id: String,
    user_display_name: String,
    device_name: Option<String>,
    client_name: String,
    client_version: Option<String>,
    last_seen_at: i64,
}

impl AdminDeviceRow {
    fn into_device(self) -> StoredAdminDevice {
        StoredAdminDevice {
            device_id: self.device_id,
            user_id: self.user_id,
            user_display_name: self.user_display_name,
            device_name: self.device_name,
            client_name: self.client_name,
            client_version: self.client_version,
            last_seen_at: self.last_seen_at,
        }
    }
}

/// Typed projection of one `user_access_blacklist_rules` row.
///
/// The enabled flag stays an integer in both backends and is converted by
/// [`Self::into_rule`].
#[derive(sqlx::FromRow)]
struct UserAccessBlacklistRuleRow {
    id: String,
    user_id: Option<String>,
    rule_type: String,
    match_value: String,
    is_enabled: i64,
    created_by: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl UserAccessBlacklistRuleRow {
    fn into_rule(self) -> StoredUserAccessBlacklistRule {
        StoredUserAccessBlacklistRule {
            id: self.id,
            user_id: self.user_id,
            rule_type: self.rule_type,
            match_value: self.match_value,
            is_enabled: self.is_enabled != 0,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Typed projection of the rule-type/value pairs evaluated per request.
#[cfg(test)]
#[derive(sqlx::FromRow)]
struct UserAccessBlacklistRuleValueRow {
    rule_type: String,
    match_value: String,
}

/// Typed projection of the EXISTS probes that decide which rule types to load.
#[derive(sqlx::FromRow)]
struct AccessBlacklistRulePresenceRow {
    has_device_rules: i64,
    has_client_rules: i64,
}

/// Typed projection of the permission groups copied between accounts.
#[derive(sqlx::FromRow)]
struct PermissionCopyUserRow {
    id: String,
    library_access_mode: String,
    can_download: i64,
    can_play: i64,
    max_simultaneous_playbacks: i64,
    allow_remux: i64,
    allow_audio_transcode: i64,
    allow_video_transcode: i64,
}

impl PermissionCopyUserRow {
    fn into_snapshot(self) -> UserPermissionCopySnapshot {
        UserPermissionCopySnapshot {
            library_access_mode: self.library_access_mode,
            library_ids: Vec::new(),
            can_download: self.can_download != 0,
            playback_policy: UserPlaybackPolicy {
                can_play: self.can_play != 0,
                max_simultaneous_playbacks: self.max_simultaneous_playbacks,
                allow_remux: self.allow_remux != 0,
                allow_audio_transcode: self.allow_audio_transcode != 0,
                allow_video_transcode: self.allow_video_transcode != 0,
            },
            content_restrictions: None,
        }
    }
}

/// Typed projection of the content-restriction join, including the owning user id.
///
/// One row is emitted per stored tag, so callers fold the rows into one
/// [`UserContentRestrictions`] per user.
#[derive(sqlx::FromRow)]
struct UserContentRestrictionTagRow {
    user_id: String,
    rating_system: String,
    maximum_rating: Option<String>,
    allow_unrated: i64,
    version: i64,
    updated_at: i64,
    tag_kind: Option<String>,
    tag: Option<String>,
}

impl UserContentRestrictionTagRow {
    fn merge_into(
        self,
        restrictions_by_user: &mut HashMap<String, UserContentRestrictions>,
    ) -> Result<(), StorageError> {
        let Self {
            user_id,
            rating_system,
            maximum_rating,
            allow_unrated,
            version,
            updated_at,
            tag_kind,
            tag,
        } = self;
        let restrictions =
            restrictions_by_user
                .entry(user_id)
                .or_insert_with(|| UserContentRestrictions {
                    rating_system,
                    maximum_rating,
                    allow_unrated: allow_unrated != 0,
                    allowed_tags: Vec::new(),
                    blocked_tags: Vec::new(),
                    version,
                    updated_at,
                });
        match (tag_kind.as_deref(), tag) {
            (None, None) => {}
            (Some("ALLOW"), Some(tag)) => restrictions.allowed_tags.push(tag),
            (Some("BLOCK"), Some(tag)) => restrictions.blocked_tags.push(tag),
            _ => {
                return Err(StorageError::Serialization(
                    "invalid user content restriction tag row".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Typed projection of the stored account preferences; the flags are integers in both backends.
#[derive(sqlx::FromRow)]
struct UserAccountPreferencesRow {
    theme: String,
    accent_color: String,
    show_media_libraries: i64,
    show_continue_watching: i64,
    audio_language: String,
    subtitle_language: String,
    auto_play_next_episode: i64,
    version: i64,
    updated_at: i64,
}

/// Typed projection of the stored library access mode of one user.
#[derive(sqlx::FromRow)]
struct UserLibraryAccessModeRow {
    id: String,
    library_access_mode: Option<String>,
}

impl Database {
    pub(crate) async fn apply_user_permission_preset(
        &self,
        user_id: &str,
        preset: ApplyUserPermissionPreset<'_>,
    ) -> Result<bool, StorageError> {
        let permissions = preset.permissions;
        let valid_library_access = match permissions.library_access_mode {
            "ALL" | "NONE" => permissions.library_ids.is_empty(),
            "SELECTED" => !permissions.library_ids.is_empty(),
            _ => false,
        };
        if preset.preset_id.trim().is_empty()
            || preset.preset_name.trim().is_empty()
            || preset.preset_version <= 0
            || (preset.can_manage_server && !preset.is_admin)
            || permissions.max_simultaneous_playbacks < 0
            || !valid_library_access
            || permissions.library_ids.iter().collect::<HashSet<_>>().len()
                != permissions.library_ids.len()
        {
            return Err(StorageError::Conflict(
                "user permission preset snapshot is invalid".to_owned(),
            ));
        }

        let mut transaction = self.begin_metadata_write_transaction().await?;
        if !preset.can_manage_server {
            // Serialize concurrent manager demotions/disables/deletes on PostgreSQL so two
            // transactions cannot each observe the other's active manager row and remove the last
            // manager together.
            self.lock_user_manager_invariant_in_transaction(&mut transaction)
                .await?;
        }
        let row_lock = self.for_update_clause();
        let user_query = format!(
            "SELECT is_disabled, disabled_reason, can_manage_server, deleted_at FROM users WHERE id = ?{row_lock}"
        );
        let Some(current) = self
            .query_as::<UserPermissionStateRow>(sqlx::AssertSqlSafe(user_query))
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(false);
        };
        if current.deleted_at.is_some() {
            return Ok(false);
        }

        let current_disabled = current.is_disabled != 0;
        let current_can_manage_server = current.can_manage_server != 0;
        if current_can_manage_server && !current_disabled && !preset.can_manage_server {
            let remaining: i64 = self
                .query_scalar(
                    "SELECT COUNT(*) FROM users
                     WHERE can_manage_server = 1 AND is_disabled = 0
                       AND deleted_at IS NULL AND id != ?",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if remaining == 0 {
                return Err(StorageError::LastManager);
            }
        }

        if permissions.library_access_mode == "SELECTED" {
            for library_id in permissions.library_ids {
                let enabled_regular_library: i64 = self
                    .query_scalar(
                        "SELECT COUNT(*) FROM libraries
                         WHERE id = ? AND is_enabled = 1 AND system_kind IS NULL
                           AND kind IN ('MOVIE', 'SERIES', 'MIXED', 'HOMEVIDEOS')",
                    )
                    .bind(library_id)
                    .fetch_one(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                if enabled_regular_library != 1 {
                    return Err(StorageError::Conflict(
                        "user permission preset references an unavailable library".to_owned(),
                    ));
                }
            }
        }

        let updated = self
            .query(
                "UPDATE users
                 SET is_admin = ?, can_manage_server = ?, can_download = ?, can_play = ?,
                     max_simultaneous_playbacks = ?, allow_remux = ?, allow_audio_transcode = ?,
                     allow_video_transcode = ?, library_access_mode = ?, updated_at = unixepoch()
                 WHERE id = ? AND deleted_at IS NULL",
            )
            .bind(database_flag(preset.is_admin))
            .bind(database_flag(preset.can_manage_server))
            .bind(database_flag(permissions.can_download))
            .bind(database_flag(permissions.can_play))
            .bind(permissions.max_simultaneous_playbacks)
            .bind(database_flag(permissions.allow_remux))
            .bind(database_flag(permissions.allow_audio_transcode))
            .bind(database_flag(permissions.allow_video_transcode))
            .bind(permissions.library_access_mode)
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if updated.rows_affected() != 1 {
            return Ok(false);
        }

        self.query("DELETE FROM user_library_access WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if permissions.library_access_mode == "SELECTED" {
            for library_id in permissions.library_ids {
                self.query(
                    "INSERT INTO user_library_access (user_id, library_id, can_view)
                     VALUES (?, ?, 1)",
                )
                .bind(user_id)
                .bind(library_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        }

        self.query(
            "INSERT INTO user_permission_preset_sources
             (user_id, preset_id, preset_name, preset_version, applied_at)
             VALUES (?, ?, ?, ?, unixepoch())
             ON CONFLICT(user_id) DO UPDATE SET
                 preset_id = excluded.preset_id,
                 preset_name = excluded.preset_name,
                 preset_version = excluded.preset_version,
                 applied_at = excluded.applied_at",
        )
        .bind(user_id)
        .bind(preset.preset_id)
        .bind(preset.preset_name)
        .bind(preset.preset_version)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;

        transaction.commit().await.map_err(self.sqlx_err())?;
        // The preset replaces `library_access_mode` and every `user_library_access` row above.
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        Ok(true)
    }

    pub(crate) async fn user_permission_preset_source(
        &self,
        user_id: &str,
    ) -> Result<Option<StoredUserPermissionPresetSource>, StorageError> {
        self.query(
            "SELECT preset_id, preset_name, preset_version, applied_at
             FROM user_permission_preset_sources WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_user_permission_preset_source)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn user_permission_preset_sources(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, StoredUserPermissionPresetSource>, StorageError> {
        self.users_repo()
            .user_permission_preset_sources(user_ids)
            .await
    }

    pub(crate) async fn has_users(&self) -> Result<bool, StorageError> {
        self.query_scalar("SELECT CASE WHEN EXISTS(SELECT 1 FROM users LIMIT 1) THEN 1 ELSE 0 END")
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    async fn lock_user_manager_invariant_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
    ) -> Result<(), StorageError> {
        if self.is_postgres() {
            self.query(USER_MANAGER_INVARIANT_LOCK_POSTGRES_SQL)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(crate) async fn insert_initial_user(
        &self,
        id: &str,
        username_normalized: &str,
        display_name: &str,
        password_hash: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        if self.is_postgres() {
            self.query(INITIAL_USER_BOOTSTRAP_LOCK_POSTGRES_SQL)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let inserted = self
            .query(
                "INSERT INTO users (
                id, username_normalized, display_name, password_hash,
                is_admin, can_manage_server, can_remote_access, max_simultaneous_playbacks
            )
            SELECT ?, ?, ?, ?, 1, 1, 1, 2
            WHERE NOT EXISTS (SELECT 1 FROM users)",
            )
            .bind(id)
            .bind(username_normalized)
            .bind(display_name)
            .bind(password_hash)
            .execute(&mut *transaction)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(inserted)
    }

    pub(crate) async fn insert_user(
        &self,
        id: &str,
        username_normalized: &str,
        display_name: &str,
        password_hash: &str,
        is_admin: bool,
        has_password: bool,
    ) -> Result<(), StorageError> {
        self.insert_user_with_email(NewStoredUser {
            id,
            username_normalized,
            display_name,
            password_hash,
            is_admin,
            has_password,
            email: None,
        })
        .await
    }

    pub(crate) async fn insert_user_with_email(
        &self,
        user: NewStoredUser<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO users (
                id, username_normalized, display_name, password_hash,
                is_admin, can_manage_server, can_remote_access, has_password, email,
                max_simultaneous_playbacks
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 2)",
        )
        .bind(user.id)
        .bind(user.username_normalized)
        .bind(user.display_name)
        .bind(user.password_hash)
        .bind(database_flag(user.is_admin))
        .bind(database_flag(user.is_admin))
        .bind(database_flag(user.is_admin))
        .bind(database_flag(user.has_password))
        .bind(user.email)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn insert_user_with_email_and_permissions(
        &self,
        user: NewStoredUser<'_>,
        permissions: NewStoredUserPermissions<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO users (
                id, username_normalized, display_name, password_hash,
                is_admin, can_manage_server, can_remote_access, has_password, email,
                can_download, can_play, max_simultaneous_playbacks,
                allow_remux, allow_audio_transcode, allow_video_transcode,
                library_access_mode
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(user.id)
        .bind(user.username_normalized)
        .bind(user.display_name)
        .bind(user.password_hash)
        .bind(database_flag(user.is_admin))
        .bind(database_flag(user.is_admin))
        .bind(database_flag(user.is_admin))
        .bind(database_flag(user.has_password))
        .bind(user.email)
        .bind(database_flag(permissions.can_download))
        .bind(database_flag(permissions.can_play))
        .bind(permissions.max_simultaneous_playbacks)
        .bind(database_flag(permissions.allow_remux))
        .bind(database_flag(permissions.allow_audio_transcode))
        .bind(database_flag(permissions.allow_video_transcode))
        .bind(permissions.library_access_mode)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;

        if permissions.library_access_mode == "SELECTED" {
            for library_id in permissions.library_ids {
                self.query(
                    "INSERT INTO user_library_access (user_id, library_id, can_view)
                     VALUES (?, ?, 1)",
                )
                .bind(user.id)
                .bind(library_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        }

        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn get_user_playback_policy(
        &self,
        user_id: &str,
    ) -> Result<Option<UserPlaybackPolicy>, StorageError> {
        self.query_as::<UserPlaybackPolicyRow>(
            "SELECT can_play, max_simultaneous_playbacks, allow_remux,
                    allow_audio_transcode, allow_video_transcode
             FROM users WHERE id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(UserPlaybackPolicyRow::into_policy))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_user_playback_policy(
        &self,
        user_id: &str,
        policy: UserPlaybackPolicy,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE users
             SET can_play = ?, max_simultaneous_playbacks = ?, allow_remux = ?,
                 allow_audio_transcode = ?, allow_video_transcode = ?, updated_at = unixepoch()
             WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(database_flag(policy.can_play))
        .bind(policy.max_simultaneous_playbacks)
        .bind(database_flag(policy.allow_remux))
        .bind(database_flag(policy.allow_audio_transcode))
        .bind(database_flag(policy.allow_video_transcode))
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_user_by_username(
        &self,
        username_normalized: &str,
    ) -> Result<Option<StoredUser>, StorageError> {
        self.query(
            "SELECT id, username_normalized, display_name, password_hash,
                    has_password,
                    is_disabled, disabled_reason, disabled_message, disabled_at,
                    is_admin, can_manage_server,
                    can_remote_access, can_download, email, email_verified_at,
                    deleted_at, deletion_purge_at, last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = users.id),
                        last_login_at
                    ) AS last_activity_at
             FROM users WHERE username_normalized = ?",
        )
        .bind(username_normalized)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_user)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_users_by_display_name_exact(
        &self,
        display_name: &str,
    ) -> Result<Vec<StoredUser>, StorageError> {
        self.query(
            "SELECT id, username_normalized, display_name, password_hash,
                    has_password,
                    is_disabled, disabled_reason, disabled_message, disabled_at,
                    is_admin, can_manage_server,
                    can_remote_access, can_download, email, email_verified_at,
                    deleted_at, deletion_purge_at, last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = users.id),
                        last_login_at
                    ) AS last_activity_at
             FROM users WHERE display_name = ? ORDER BY id LIMIT 2",
        )
        .bind(display_name)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_user)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_users_by_normalized_usernames(
        &self,
        usernames: &[String],
    ) -> Result<Vec<StoredUser>, StorageError> {
        self.fetch_rows_by_chunked_ids(usernames, BATCH_INSERT_CHUNK_SIZE, &[], |placeholders| {
            format!(
                "SELECT id, username_normalized, display_name, password_hash,
                            has_password,
                            is_disabled, disabled_reason, disabled_message, disabled_at,
                            is_admin, can_manage_server,
                            can_remote_access, can_download, email, email_verified_at,
                            deleted_at, deletion_purge_at, last_login_at,
                            COALESCE(
                                (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                                 FROM access_tokens at WHERE at.user_id = users.id),
                                last_login_at
                            ) AS last_activity_at
                     FROM users WHERE username_normalized IN ({placeholders})
                     ORDER BY username_normalized"
            )
        })
        .await?
        .into_iter()
        .map(stored_user)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn user_exists(&self, user_id: &str) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM users WHERE id = ?) THEN 1 ELSE 0 END",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_users(&self) -> Result<Vec<StoredUser>, StorageError> {
        self.list_users_with_disabled(false).await
    }

    /// Paginated active-user listing with optional case-insensitive substring search against
    /// `username_normalized` and `display_name`, running on `self.read_pool()`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn list_users_paginated(
        &self,
        search: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredUser>, i64), StorageError> {
        let offset = offset.max(0);
        let limit = limit.clamp(1, 200);
        let needle = search
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| {
                let escaped = value
                    .to_ascii_lowercase()
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                format!("%{escaped}%")
            });
        let search_clause = if needle.is_some() {
            " AND (LOWER(username_normalized) LIKE ? ESCAPE '\\' OR LOWER(display_name) LIKE ? ESCAPE '\\')"
        } else {
            ""
        };
        let count_sql = format!("SELECT COUNT(*) FROM users WHERE is_disabled = 0{search_clause}");
        let page_sql = format!(
            "SELECT id, username_normalized, display_name, password_hash,
                    has_password,
                    is_disabled, disabled_reason, disabled_message, disabled_at,
                    is_admin, can_manage_server,
                    can_remote_access, can_download, email, email_verified_at,
                    deleted_at, deletion_purge_at, last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = users.id),
                        last_login_at
                    ) AS last_activity_at
             FROM users
             WHERE is_disabled = 0{search_clause}
             ORDER BY username_normalized ASC, id ASC
             LIMIT ? OFFSET ?"
        );
        let count_future = async {
            let mut stmt = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql));
            if let Some(ref pattern) = needle {
                stmt = stmt.bind(pattern).bind(pattern);
            }
            stmt.fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };
        let page_future = async {
            let mut stmt = self.query_dynamic(sqlx::AssertSqlSafe(page_sql));
            if let Some(ref pattern) = needle {
                stmt = stmt.bind(pattern).bind(pattern);
            }
            stmt.bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
                .into_iter()
                .map(stored_user)
                .collect::<Result<Vec<_>, _>>()
                .map_err(self.sqlx_err())
        };
        let (total, users) = tokio::try_join!(count_future, page_future)?;
        Ok((users, total))
    }

    pub(crate) async fn list_all_users(&self) -> Result<Vec<StoredUser>, StorageError> {
        self.list_users_with_disabled(true).await
    }

    fn admin_user_select_columns(&self) -> String {
        let max_function = self.scalar_max_function();
        let activity_expression = format!(
            "NULLIF({max_function}(
                COALESCE(users.last_login_at, 0),
                COALESCE((SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                          FROM access_tokens at WHERE at.user_id = users.id), 0),
                COALESCE((SELECT MAX(COALESCE(ws.last_seen_at, ws.created_at))
                          FROM web_sessions ws WHERE ws.user_id = users.id), 0),
                COALESCE((SELECT MAX(ps.last_event_at)
                          FROM playback_sessions ps WHERE ps.user_id = users.id), 0),
                COALESCE((SELECT MAX(wps.last_heartbeat_at)
                          FROM web_playback_sessions wps WHERE wps.user_id = users.id), 0)
            ), 0)"
        );
        format!(
            "id, username_normalized, display_name, has_password,
             is_disabled, disabled_reason, disabled_message, disabled_at,
             is_admin, can_manage_server, can_remote_access,
             can_download, email, email_verified_at, deleted_at,
             deletion_purge_at, last_login_at,
             {activity_expression} AS last_activity_at,
             created_at,
             (SELECT COUNT(*) FROM (
                 SELECT ps.play_session_id
                 FROM playback_sessions ps
                 WHERE ps.user_id = users.id
                   AND ps.state IN ('PLAYING', 'PAUSED')
                   AND ps.last_event_at > unixepoch() - {PLAYBACK_SESSION_STALE_AFTER_SECONDS}
                 UNION
                 SELECT wps.play_session_id
                 FROM web_playback_sessions wps
                 WHERE wps.user_id = users.id AND wps.state = 'ACTIVE'
                   AND wps.last_heartbeat_at > unixepoch() - {PLAYBACK_SESSION_STALE_AFTER_SECONDS}
                   AND wps.expires_at >= unixepoch()
             ) active_playback_sessions) AS current_playback_count"
        )
    }

    pub(crate) async fn find_admin_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<StoredAdminUserListItem>, StorageError> {
        let columns = self.admin_user_select_columns();
        let query = format!("SELECT {columns} FROM users WHERE id = ?");
        self.query(sqlx::AssertSqlSafe(query))
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .map(stored_admin_user_list_item)
            .transpose()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn query_admin_users(
        &self,
        status: AdminUserStatusFilter,
        search: Option<&str>,
        sort_by: AdminUserSortField,
        descending: bool,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<StoredAdminUserListItem>, i64), StorageError> {
        let status_clause = match status {
            AdminUserStatusFilter::All => "deleted_at IS NULL",
            AdminUserStatusFilter::Active => "deleted_at IS NULL AND is_disabled = 0",
            AdminUserStatusFilter::Disabled => "deleted_at IS NULL AND is_disabled = 1",
            AdminUserStatusFilter::Deleted => "deleted_at IS NOT NULL",
        };
        let search_pattern = search.map(|search| {
            let escaped = search
                .to_lowercase()
                .replace('!', "!!")
                .replace('%', "!%")
                .replace('_', "!_");
            format!("%{escaped}%")
        });
        let mut where_builder = SqlWhereBuilder::new();
        where_builder.push(status_clause).push_if(
            search_pattern.is_some(),
            "(
                LOWER(username_normalized) LIKE ? ESCAPE '!'
                OR LOWER(display_name) LIKE ? ESCAPE '!'
                OR LOWER(COALESCE(email, '')) LIKE ? ESCAPE '!'
            )",
        );
        let where_clause = where_builder.to_predicates();
        let count_query = format!("SELECT COUNT(*) FROM users WHERE {where_clause}");
        let mut count_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        if let Some(search_pattern) = search_pattern.as_deref() {
            count_statement = count_statement
                .bind(search_pattern)
                .bind(search_pattern)
                .bind(search_pattern);
        }
        let total_count = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let columns = self.admin_user_select_columns();
        let sort_column = match sort_by {
            AdminUserSortField::Created => "created_at",
            AdminUserSortField::LastLogin => "last_login_at",
            AdminUserSortField::LastActivity => "last_activity_at",
        };
        let direction = if descending { "DESC" } else { "ASC" };
        let list_query = format!(
            "SELECT {columns}
             FROM users
             WHERE {where_clause}
             ORDER BY {sort_column} {direction} NULLS LAST,
                      username_normalized ASC, id ASC
             LIMIT ? OFFSET ?"
        );
        let mut list_statement = self.query(sqlx::AssertSqlSafe(list_query));
        if let Some(search_pattern) = search_pattern.as_deref() {
            list_statement = list_statement
                .bind(search_pattern)
                .bind(search_pattern)
                .bind(search_pattern);
        }
        let rows = list_statement
            .bind(limit.clamp(1, 100))
            .bind(offset.max(0))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let users = rows
            .into_iter()
            .map(stored_admin_user_list_item)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((users, total_count))
    }

    pub(crate) async fn find_user_display_names(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, String>, StorageError> {
        self.users_repo()
            .list_user_display_names_by_ids(user_ids)
            .await
    }

    async fn list_users_with_disabled(
        &self,
        include_disabled: bool,
    ) -> Result<Vec<StoredUser>, StorageError> {
        let where_clause = if include_disabled {
            ""
        } else {
            " WHERE is_disabled = 0"
        };
        // A directory listing is bounded: past this many accounts the caller should page.
        let limit = MAX_USER_DIRECTORY_ENTRIES + 1;
        let query = format!(
            "SELECT id, username_normalized, display_name, password_hash,
                    has_password,
                    is_disabled, disabled_reason, disabled_message, disabled_at,
                    is_admin, can_manage_server,
                    can_remote_access, can_download, email, email_verified_at,
                    deleted_at, deletion_purge_at, last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = users.id),
                        last_login_at
                    ) AS last_activity_at
             FROM users{where_clause} ORDER BY username_normalized LIMIT ?"
        );
        let mut users: Vec<StoredUser> = self
            .query(sqlx::AssertSqlSafe(query))
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_user)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        if users.len() as i64 > MAX_USER_DIRECTORY_ENTRIES {
            tracing::warn!(
                limit = MAX_USER_DIRECTORY_ENTRIES,
                "user directory exceeded its bound; the listing is truncated"
            );
            users.truncate(MAX_USER_DIRECTORY_ENTRIES as usize);
        }
        Ok(users).map_err(self.sqlx_err())
    }

    pub(crate) async fn query_users(
        &self,
        is_disabled: Option<bool>,
        name_starts_with_or_greater: Option<&str>,
        descending: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredUser>, i64), StorageError> {
        let mut where_builder = SqlWhereBuilder::new();
        where_builder
            .push_if(is_disabled.is_some(), "is_disabled = ?")
            .push_if(
                name_starts_with_or_greater.is_some(),
                "username_normalized >= ?",
            );
        let where_clause = where_builder.to_where_clause();
        let direction = if descending { "DESC" } else { "ASC" };
        let query = format!(
            "SELECT id, username_normalized, display_name, password_hash,
                    has_password,
                    is_disabled, disabled_reason, disabled_message, disabled_at,
                    is_admin, can_manage_server,
                    can_remote_access, can_download, email, email_verified_at,
                    deleted_at, deletion_purge_at, last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = users.id),
                        last_login_at
                    ) AS last_activity_at,
                    COUNT(*) OVER () AS total_count
             FROM users{where_clause}
             ORDER BY username_normalized {direction}, id {direction}
             LIMIT ? OFFSET ?"
        );
        let mut query = self.query(sqlx::AssertSqlSafe(query));
        if let Some(is_disabled) = is_disabled {
            query = query.bind(database_flag(is_disabled));
        }
        if let Some(name_starts_with_or_greater) = name_starts_with_or_greater {
            query = query.bind(name_starts_with_or_greater);
        }
        let rows = query
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let total_count = match rows.first() {
            Some(row) => row
                .try_get::<i64, _>("total_count")
                .map_err(self.sqlx_err())?,
            None => 0,
        };
        let users = rows
            .into_iter()
            .map(stored_user)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((users, total_count))
    }

    pub(crate) async fn find_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<StoredUser>, StorageError> {
        self.query(
            "SELECT id, username_normalized, display_name, password_hash,
                    has_password,
                    is_disabled, disabled_reason, disabled_message, disabled_at,
                    is_admin, can_manage_server,
                    can_remote_access, can_download, email, email_verified_at,
                    deleted_at, deletion_purge_at, last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = users.id),
                        last_login_at
                    ) AS last_activity_at
             FROM users WHERE id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_user)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_user_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        email: Option<Option<&str>>,
    ) -> Result<Option<StoredUser>, StorageError> {
        let email_was_provided = email.is_some();
        let email = email.flatten();
        self.query(
            "UPDATE users
             SET display_name = COALESCE(?, display_name),
                 email = CASE WHEN ? != 0 THEN ? ELSE email END,
                 email_verified_at = CASE
                    WHEN ? != 0 AND LOWER(COALESCE(email, '')) != LOWER(COALESCE(?, ''))
                    THEN NULL ELSE email_verified_at END,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(display_name)
        .bind(database_flag(email_was_provided))
        .bind(email)
        .bind(database_flag(email_was_provided))
        .bind(email)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        // The cached principal carries the display name, so a profile edit is visible next request.
        self.auth_cache().invalidate_users();
        self.find_user_by_id(user_id).await
    }

    pub(crate) async fn update_user(
        &self,
        user_id: &str,
        update: UpdateUser<'_>,
    ) -> Result<Option<StoredUser>, StorageError> {
        Ok(self
            .update_user_with_hls_session_ids(user_id, update)
            .await?
            .map(|(user, _)| user))
    }

    pub(crate) async fn update_user_with_hls_session_ids(
        &self,
        user_id: &str,
        update: UpdateUser<'_>,
    ) -> Result<Option<(StoredUser, Vec<String>)>, StorageError> {
        let retry_deadline = Instant::now() + SQLITE_USER_UPDATE_RETRY_WINDOW;
        loop {
            match self.update_user_once(user_id, &update).await {
                Err(error)
                    if self.is_sqlite()
                        && is_sqlite_lock_error(&error)
                        && Instant::now() < retry_deadline =>
                {
                    tokio::time::sleep(SQLITE_USER_UPDATE_RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }

    async fn update_user_once(
        &self,
        user_id: &str,
        update: &UpdateUser<'_>,
    ) -> Result<Option<(StoredUser, Vec<String>)>, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        if update.can_manage_server == Some(false) || update.is_disabled == Some(true) {
            self.lock_user_manager_invariant_in_transaction(&mut transaction)
                .await?;
        }
        let row_lock = self.for_update_clause();
        let user_query = format!(
            "SELECT is_disabled, disabled_reason, can_manage_server, deleted_at
             FROM users WHERE id = ?{row_lock}"
        );
        let Some(current) = self
            .query_as::<UserPermissionStateRow>(sqlx::AssertSqlSafe(user_query))
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        if current.deleted_at.is_some() {
            return Ok(None);
        }
        let current_disabled = current.is_disabled != 0;
        let current_can_manage = current.can_manage_server != 0;
        let next_disabled = update.is_disabled.unwrap_or(current_disabled);
        let next_can_manage = update.can_manage_server.unwrap_or(current_can_manage);
        let is_disabled = update.is_disabled.map(database_flag);
        let is_admin = update.is_admin.map(database_flag);
        let can_manage_server = update.can_manage_server.map(database_flag);
        let can_remote_access = update.can_remote_access.map(database_flag);
        let can_download = update.can_download.map(database_flag);
        if current_can_manage && (!next_can_manage || next_disabled) {
            let remaining: i64 = self
                .query_scalar(
                    "SELECT COUNT(*) FROM users
                 WHERE can_manage_server = 1 AND is_disabled = 0
                   AND deleted_at IS NULL AND id != ?",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if remaining == 0 {
                return Err(StorageError::LastManager);
            }
        }
        let hls_session_ids = if !current_disabled && next_disabled {
            self.query_scalar(
                "SELECT id FROM web_playback_sessions
                 WHERE user_id = ? AND state = 'ACTIVE' AND plan = 'SERVER_HLS'
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(user_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        } else {
            Vec::new()
        };
        let now: i64 = self
            .query_scalar("SELECT unixepoch()")
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let (update_reason_meta, next_reason, next_message, next_disabled_at): (
            bool,
            &str,
            &str,
            Option<i64>,
        ) =
            match update.is_disabled {
                Some(true) => {
                    let reason = update
                        .disabled_reason
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("admin_manual");
                    let message = update.disabled_message.map(str::trim).unwrap_or(
                        if reason == "admin_manual" {
                            "disabled by admin"
                        } else {
                            ""
                        },
                    );
                    (true, reason, message, Some(now))
                }
                Some(false) => (true, "", "", None),
                None => (false, "", "", None),
            };
        if update_reason_meta {
            self.query(
                "UPDATE users
                 SET display_name = COALESCE(?, display_name),
                     password_hash = COALESCE(?, password_hash),
                     has_password = COALESCE(?, has_password),
                     is_disabled = COALESCE(?, is_disabled),
                     disabled_reason = ?,
                     disabled_message = ?,
                     disabled_at = ?,
                     is_admin = COALESCE(?, is_admin),
                     can_manage_server = COALESCE(?, can_manage_server),
                     can_remote_access = COALESCE(?, can_remote_access),
                     can_download = COALESCE(?, can_download),
                     updated_at = ?
                 WHERE id = ?",
            )
            .bind(update.display_name)
            .bind(update.password_hash)
            .bind(update.has_password.map(database_flag))
            .bind(is_disabled)
            .bind(next_reason)
            .bind(next_message)
            .bind(next_disabled_at)
            .bind(is_admin)
            .bind(can_manage_server)
            .bind(can_remote_access)
            .bind(can_download)
            .bind(now)
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else {
            self.query(
                "UPDATE users
                 SET display_name = COALESCE(?, display_name),
                     password_hash = COALESCE(?, password_hash),
                     has_password = COALESCE(?, has_password),
                     is_disabled = COALESCE(?, is_disabled),
                     is_admin = COALESCE(?, is_admin),
                     can_manage_server = COALESCE(?, can_manage_server),
                     can_remote_access = COALESCE(?, can_remote_access),
                     can_download = COALESCE(?, can_download),
                     updated_at = ?
                 WHERE id = ?",
            )
            .bind(update.display_name)
            .bind(update.password_hash)
            .bind(update.has_password.map(database_flag))
            .bind(is_disabled)
            .bind(is_admin)
            .bind(can_manage_server)
            .bind(can_remote_access)
            .bind(can_download)
            .bind(now)
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        if !current_disabled && next_disabled {
            self.revoke_user_sessions_and_playback_in_transaction(&mut transaction, user_id, now)
                .await?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        // Disabling, demoting or re-flagging a user must invalidate the cached principal and
        // access context before the next request is served.
        self.auth_cache().invalidate_users();
        Ok(self
            .find_user_by_id(user_id)
            .await?
            .map(|user| (user, hls_session_ids)))
    }

    /// Atomically disables a user with `reason`/`message` ONLY if the user is currently enabled
    /// or already disabled for the same `reason`. Never overwrites another active reason (e.g.
    /// `admin_manual` or `risk:*`).
    pub(crate) async fn set_user_disabled_if_not_other_reason(
        &self,
        user_id: &str,
        reason: &str,
        message: &str,
    ) -> Result<bool, StorageError> {
        let retry_deadline = Instant::now() + SQLITE_USER_UPDATE_RETRY_WINDOW;
        loop {
            match self
                .set_user_disabled_if_not_other_reason_once(user_id, reason, message)
                .await
            {
                Err(error)
                    if self.is_sqlite()
                        && is_sqlite_lock_error(&error)
                        && Instant::now() < retry_deadline =>
                {
                    tokio::time::sleep(SQLITE_USER_UPDATE_RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }

    async fn set_user_disabled_if_not_other_reason_once(
        &self,
        user_id: &str,
        reason: &str,
        message: &str,
    ) -> Result<bool, StorageError> {
        let trimmed_reason = reason.trim();
        let trimmed_message = message.trim();
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.lock_user_manager_invariant_in_transaction(&mut transaction)
            .await?;
        let row_lock = self.for_update_clause();
        let user_query = format!(
            "SELECT is_disabled, disabled_reason, can_manage_server, deleted_at
             FROM users WHERE id = ?{row_lock}"
        );
        let Some(current) = self
            .query_as::<UserPermissionStateRow>(sqlx::AssertSqlSafe(user_query))
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(false);
        };
        if current.deleted_at.is_some() {
            return Ok(false);
        }
        let current_disabled = current.is_disabled != 0;
        let current_reason = current.disabled_reason.trim();
        if current_disabled && current_reason != trimmed_reason {
            return Ok(false);
        }
        if current.can_manage_server != 0 && !current_disabled {
            let remaining: i64 = self
                .query_scalar(
                    "SELECT COUNT(*) FROM users
                     WHERE can_manage_server = 1 AND is_disabled = 0
                       AND deleted_at IS NULL AND id != ?",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if remaining == 0 {
                return Err(StorageError::LastManager);
            }
        }
        let now: i64 = self
            .query_scalar("SELECT unixepoch()")
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let updated = self
            .query(
                "UPDATE users
                 SET is_disabled = 1,
                     disabled_reason = ?,
                     disabled_message = ?,
                     disabled_at = ?,
                     updated_at = ?
                 WHERE id = ? AND deleted_at IS NULL
                   AND (is_disabled = 0 OR disabled_reason = ?)",
            )
            .bind(trimmed_reason)
            .bind(trimmed_message)
            .bind(now)
            .bind(now)
            .bind(user_id)
            .bind(trimmed_reason)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if updated.rows_affected() != 1 {
            return Ok(false);
        }
        if !current_disabled {
            self.revoke_user_sessions_and_playback_in_transaction(&mut transaction, user_id, now)
                .await?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.auth_cache().invalidate_users();
        Ok(true)
    }

    /// Atomically re-enables a user ONLY if `is_disabled = 1` AND `disabled_reason = expected_reason`.
    pub(crate) async fn clear_user_disabled_if_reason(
        &self,
        user_id: &str,
        expected_reason: &str,
    ) -> Result<ClearUserDisabledOutcome, StorageError> {
        let retry_deadline = Instant::now() + SQLITE_USER_UPDATE_RETRY_WINDOW;
        loop {
            match self
                .clear_user_disabled_if_reason_once(user_id, expected_reason)
                .await
            {
                Err(error)
                    if self.is_sqlite()
                        && is_sqlite_lock_error(&error)
                        && Instant::now() < retry_deadline =>
                {
                    tokio::time::sleep(SQLITE_USER_UPDATE_RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }

    async fn clear_user_disabled_if_reason_once(
        &self,
        user_id: &str,
        expected_reason: &str,
    ) -> Result<ClearUserDisabledOutcome, StorageError> {
        let trimmed_expected = expected_reason.trim();
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let Some(current) = self
            .query_as::<UserPermissionStateRow>(
                "SELECT is_disabled, disabled_reason, can_manage_server, deleted_at
                 FROM users WHERE id = ?",
            )
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(ClearUserDisabledOutcome::NotFound);
        };
        if current.deleted_at.is_some() {
            return Ok(ClearUserDisabledOutcome::NotFound);
        }
        if current.is_disabled == 0 {
            return Ok(ClearUserDisabledOutcome::NotDisabled);
        }
        if current.disabled_reason.trim() != trimmed_expected {
            return Ok(ClearUserDisabledOutcome::DifferentReason(
                current.disabled_reason,
            ));
        }
        let now: i64 = self
            .query_scalar("SELECT unixepoch()")
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let res = self
            .query(
                "UPDATE users
                 SET is_disabled = 0,
                     disabled_reason = '',
                     disabled_message = '',
                     disabled_at = NULL,
                     updated_at = ?
                 WHERE id = ? AND deleted_at IS NULL
                   AND is_disabled = 1 AND disabled_reason = ?",
            )
            .bind(now)
            .bind(user_id)
            .bind(trimmed_expected)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        if res.rows_affected() > 0 {
            self.auth_cache().invalidate_users();
            Ok(ClearUserDisabledOutcome::Cleared)
        } else {
            Ok(ClearUserDisabledOutcome::NotDisabled)
        }
    }

    pub(crate) async fn list_disabled_users(
        &self,
        reason_filter: Option<&str>,
    ) -> Result<Vec<StoredUser>, StorageError> {
        let limit = MAX_USER_DIRECTORY_ENTRIES * 10;
        let trimmed_reason = reason_filter.map(str::trim).filter(|s| !s.is_empty());
        let rows = if let Some(reason) = trimmed_reason {
            self.query(
                "SELECT id, username_normalized, display_name, password_hash,
                        has_password,
                        is_disabled, disabled_reason, disabled_message, disabled_at,
                        is_admin, can_manage_server,
                        can_remote_access, can_download, email, email_verified_at,
                        deleted_at, deletion_purge_at, last_login_at,
                        COALESCE(
                            (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                             FROM access_tokens at WHERE at.user_id = users.id),
                            last_login_at
                        ) AS last_activity_at
                 FROM users
                 WHERE deleted_at IS NULL AND is_disabled = 1 AND disabled_reason = ?
                 ORDER BY username_normalized
                 LIMIT ?",
            )
            .bind(reason)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        } else {
            self.query(
                "SELECT id, username_normalized, display_name, password_hash,
                        has_password,
                        is_disabled, disabled_reason, disabled_message, disabled_at,
                        is_admin, can_manage_server,
                        can_remote_access, can_download, email, email_verified_at,
                        deleted_at, deletion_purge_at, last_login_at,
                        COALESCE(
                            (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                             FROM access_tokens at WHERE at.user_id = users.id),
                            last_login_at
                        ) AS last_activity_at
                 FROM users
                 WHERE deleted_at IS NULL AND is_disabled = 1
                 ORDER BY username_normalized
                 LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        };
        rows.into_iter()
            .map(stored_user)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_user(&self, user_id: &str) -> Result<bool, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.lock_user_manager_invariant_in_transaction(&mut transaction)
            .await?;
        let row_lock = self.for_update_clause();
        let user_query = format!(
            "SELECT is_disabled, can_manage_server
             FROM users WHERE id = ?{row_lock}"
        );
        let Some(current) = self
            .query_as::<UserManagerStateRow>(sqlx::AssertSqlSafe(user_query))
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(false);
        };
        let current_disabled = current.is_disabled != 0;
        let current_can_manage = current.can_manage_server != 0;
        if current_can_manage && !current_disabled {
            let remaining: i64 = self
                .query_scalar(
                    "SELECT COUNT(*) FROM users
                     WHERE can_manage_server = 1 AND is_disabled = 0
                       AND deleted_at IS NULL AND id != ?",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if remaining == 0 {
                return Err(StorageError::LastManager);
            }
        }
        self.query("DELETE FROM users WHERE id = ?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        Ok(true)
    }

    pub(crate) async fn soft_delete_user(
        &self,
        user_id: &str,
    ) -> Result<Option<Vec<String>>, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.lock_user_manager_invariant_in_transaction(&mut transaction)
            .await?;
        let row_lock = self.for_update_clause();
        let user_query = format!(
            "SELECT is_disabled, disabled_reason, can_manage_server, deleted_at
             FROM users WHERE id = ?{row_lock}"
        );
        let Some(current) = self
            .query_as::<UserPermissionStateRow>(sqlx::AssertSqlSafe(user_query))
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        if current.deleted_at.is_some() {
            return Ok(None);
        }
        let was_disabled = current.is_disabled != 0;
        let can_manage_server = current.can_manage_server != 0;
        if can_manage_server && !was_disabled {
            let remaining: i64 = self
                .query_scalar(
                    "SELECT COUNT(*) FROM users
                     WHERE can_manage_server = 1 AND is_disabled = 0
                       AND deleted_at IS NULL AND id != ?",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if remaining == 0 {
                return Err(StorageError::LastManager);
            }
        }
        let now: i64 = self
            .query_scalar("SELECT unixepoch()")
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let configured_grace_days: Option<String> = self
            .query_scalar(
                "SELECT value FROM server_settings
                 WHERE key = 'user_deletion_grace_days'",
            )
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let grace_days = normalize_user_deletion_grace_days(configured_grace_days);
        let hls_session_ids = self
            .query_scalar::<String>(
                "SELECT id FROM web_playback_sessions
                 WHERE user_id = ? AND state = 'ACTIVE' AND plan = 'SERVER_HLS'",
            )
            .bind(user_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;

        self.query(
            "UPDATE users
             SET is_disabled_before_delete = ?, is_disabled = 1,
                 deleted_at = ?, deletion_purge_at = ?, updated_at = ?
             WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(database_flag(was_disabled))
        .bind(now)
        .bind(now.saturating_add(grace_days.saturating_mul(SECONDS_PER_DAY)))
        .bind(now)
        .bind(user_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.revoke_user_sessions_and_playback_in_transaction(&mut transaction, user_id, now)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        Ok(Some(hls_session_ids))
    }

    async fn revoke_user_sessions_and_playback_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        user_id: &str,
        now: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE web_sessions
             SET revoked_at = ?, updated_at = ?
             WHERE user_id = ? AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(now)
        .bind(user_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE access_tokens
             SET revoked_at = ?, updated_at = ?
             WHERE user_id = ? AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(now)
        .bind(user_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE playback_sessions
             SET state = 'STOPPED', is_paused = 0, last_event_at = ?
             WHERE user_id = ? AND state IN ('PLAYING', 'PAUSED')",
        )
        .bind(now)
        .bind(user_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE web_playback_sessions
             SET state = 'STOPPED', updated_at = ?
             WHERE user_id = ? AND state = 'ACTIVE'",
        )
        .bind(now)
        .bind(user_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE emby_direct_playback_tickets
             SET revoked_at = CASE WHEN created_at > ? THEN created_at ELSE ? END
             WHERE user_id = ? AND revoked_at IS NULL AND expires_at >= ?",
        )
        .bind(now)
        .bind(now)
        .bind(user_id)
        .bind(now)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn restore_deleted_user(&self, user_id: &str) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE users
                 SET is_disabled = is_disabled_before_delete,
                     is_disabled_before_delete = 0,
                     deleted_at = NULL, deletion_purge_at = NULL,
                     updated_at = unixepoch()
                 WHERE id = ? AND deleted_at IS NOT NULL",
            )
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.auth_cache().invalidate_users();
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) async fn purge_deleted_user(&self, user_id: &str) -> Result<bool, StorageError> {
        let result = self
            .query("DELETE FROM users WHERE id = ? AND deleted_at IS NOT NULL")
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.auth_cache().invalidate_users();
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) async fn purge_expired_deleted_users(
        &self,
        now: i64,
        batch_limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let rows = self
            .query_scalar::<String>(
                "DELETE FROM users
                 WHERE id IN (
                     SELECT id FROM users
                     WHERE deleted_at IS NOT NULL AND deletion_purge_at <= ?
                     ORDER BY deletion_purge_at ASC, id ASC
                     LIMIT ?
                 )
                   AND deleted_at IS NOT NULL AND deletion_purge_at <= ?
                 RETURNING id",
            )
            .bind(now)
            .bind(batch_limit.clamp(1, 100))
            .bind(now)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if !rows.is_empty() {
            self.auth_cache().invalidate_users();
        }
        Ok(rows)
    }

    pub(crate) async fn find_user_emby_configuration(
        &self,
        user_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT configuration_json
             FROM user_emby_configuration WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_user_emby_configuration(
        &self,
        user_id: &str,
        configuration_json: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_emby_configuration (user_id, configuration_json)
             VALUES (?, ?)
             ON CONFLICT(user_id) DO UPDATE SET
                 configuration_json = excluded.configuration_json,
                 updated_at = unixepoch()",
        )
        .bind(user_id)
        .bind(configuration_json)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_user_emby_display_preferences(
        &self,
        user_id: &str,
        client: &str,
        display_preferences_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT preferences_json
             FROM user_emby_display_preferences
             WHERE user_id = ? AND client = ? AND display_preferences_id = ?",
        )
        .bind(user_id)
        .bind(client)
        .bind(display_preferences_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn upsert_user_emby_display_preferences(
        &self,
        user_id: &str,
        client: &str,
        display_preferences_id: &str,
        preferences_json: &str,
        now: i64,
        max_entries_per_user: i64,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO user_emby_display_preferences (
                 user_id, client, display_preferences_id, preferences_json, updated_at
             ) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(user_id, client, display_preferences_id) DO UPDATE SET
                 preferences_json = excluded.preferences_json,
                 updated_at = excluded.updated_at",
        )
        .bind(user_id)
        .bind(client)
        .bind(display_preferences_id)
        .bind(preferences_json)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;

        if max_entries_per_user > 0 {
            let count: i64 = self
                .query_scalar(
                    "SELECT COUNT(*) FROM user_emby_display_preferences WHERE user_id = ?",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let excess = count - max_entries_per_user;
            if excess > 0 {
                let victims: Vec<(String, String)> = self
                    .query_as(
                        "SELECT client, display_preferences_id
                         FROM user_emby_display_preferences
                         WHERE user_id = ?
                         ORDER BY updated_at ASC, client ASC, display_preferences_id ASC
                         LIMIT ?",
                    )
                    .bind(user_id)
                    .bind(excess)
                    .fetch_all(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                for (victim_client, victim_pref_id) in victims {
                    self.query(
                        "DELETE FROM user_emby_display_preferences
                         WHERE user_id = ? AND client = ? AND display_preferences_id = ?",
                    )
                    .bind(user_id)
                    .bind(victim_client)
                    .bind(victim_pref_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                }
            }
        }

        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn copy_user_library_settings(
        &self,
        source_user_id: &str,
        target_user_id: &str,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO user_library_access (user_id, library_id, can_view)
             SELECT ?, library_id, can_view
             FROM user_library_access WHERE user_id = ?",
        )
        .bind(target_user_id)
        .bind(source_user_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO user_library_order (user_id, library_id, position)
             SELECT ?, library_id, position
             FROM user_library_order WHERE user_id = ?",
        )
        .bind(target_user_id)
        .bind(source_user_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO user_library_order_preferences (user_id, use_admin_library_order)
             SELECT ?, use_admin_library_order
             FROM user_library_order_preferences WHERE user_id = ?
             ON CONFLICT(user_id) DO UPDATE SET
                 use_admin_library_order = excluded.use_admin_library_order,
                 updated_at = unixepoch()",
        )
        .bind(target_user_id)
        .bind(source_user_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.access_changes.invalidate_user(target_user_id);
        self.auth_cache().invalidate_users();
        Ok(())
    }

    pub(crate) async fn mark_user_logged_in(&self, user_id: &str) -> Result<(), StorageError> {
        self.query("UPDATE users SET last_login_at = unixepoch() WHERE id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn touch_access_token(&self, token_hash: &[u8]) -> Result<(), StorageError> {
        self.query(
            "UPDATE access_tokens
                SET last_seen_at = unixepoch(),
                    updated_at = unixepoch(),
                    expires_at = unixepoch() + ?
              WHERE token_hash = ? AND revoked_at IS NULL AND scope = 'FULL'",
        )
        .bind(EMBY_ACCESS_TOKEN_TTL_SECONDS)
        .bind(token_hash)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn insert_audit_event(
        &self,
        event: NewAuditEvent<'_>,
    ) -> Result<(), StorageError> {
        let actor_username = if let Some(actor_user_id) = event.actor_user_id {
            self.query_scalar::<String>("SELECT username_normalized FROM users WHERE id = ?")
                .bind(actor_user_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
        } else {
            None
        };
        let event_id = Uuid::now_v7().to_string();
        self.log_store
            .append_audit_event(super::NewAuditLogEvent {
                id: &event_id,
                actor_user_id: event.actor_user_id,
                actor_username: actor_username.as_deref(),
                event_type: event.event_type,
                target_type: event.target_type,
                target_id: event.target_id,
                metadata_json: event.metadata_json,
            })
            .await
            .map_err(|source| StorageError::Io {
                path: self.path.clone(),
                source,
            })
    }
}

fn permission_copy_groups_match(
    current: &UserPermissionCopySnapshot,
    expected: &UserPermissionCopySnapshot,
    groups: UserPermissionCopyGroups,
) -> bool {
    (!groups.library
        || (current.library_access_mode == expected.library_access_mode
            && current.library_ids == expected.library_ids))
        && (!groups.content || current.content_restrictions == expected.content_restrictions)
        && (!groups.playback
            || (current.can_download == expected.can_download
                && current.playback_policy == expected.playback_policy))
}

fn is_sqlite_lock_error(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Sqlx { source, .. }
            if source.as_database_error().is_some_and(|database_error| {
                database_error.message().contains("locked")
                    || database_error
                        .code()
                        .is_some_and(|code| code == "5" || code == "6")
            })
    )
}

mod access_and_sessions;
mod preferences_and_restrictions;
#[cfg(test)]
mod users_tests;

impl UsersRepo<'_> {
    pub(crate) async fn user_permission_preset_sources(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, StoredUserPermissionPresetSource>, StorageError> {
        let mut sources = HashMap::with_capacity(user_ids.len());
        for row in self
            .db
            .fetch_all_by_chunked_ids::<UserPermissionPresetSourceRow, _>(
                user_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT user_id, preset_id, preset_name, preset_version, applied_at
                         FROM user_permission_preset_sources WHERE user_id IN ({placeholders})"
                    )
                },
            )
            .await?
        {
            sources.insert(row.user_id.clone(), row.into_source());
        }
        Ok(sources)
    }

    pub(crate) async fn list_user_display_names_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, String>, StorageError> {
        let unique_user_ids = user_ids
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut display_names = HashMap::with_capacity(unique_user_ids.len());
        for row in self
            .db
            .fetch_all_by_chunked_ids::<UserDisplayNameRow, _>(
                &unique_user_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!("SELECT id, display_name FROM users WHERE id IN ({placeholders})")
                },
            )
            .await?
        {
            display_names.insert(row.id, row.display_name);
        }
        Ok(display_names)
    }
}
