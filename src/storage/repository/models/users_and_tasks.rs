use super::super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DashboardStats {
    pub(crate) movie_count: i64,
    pub(crate) series_count: i64,
    pub(crate) user_count: i64,
}

pub(crate) struct CachedDashboardStats {
    pub(crate) computed_at: i64,
    pub(crate) stats: DashboardStats,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct StoredCatalogItemCounts {
    pub(crate) movie_count: i64,
    pub(crate) series_count: i64,
    pub(crate) video_count: i64,
    pub(crate) episode_count: i64,
    pub(crate) box_set_count: i64,
    pub(crate) item_count: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredUser {
    pub(crate) id: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) password_hash: String,
    pub(crate) has_password: bool,
    pub(crate) is_disabled: bool,
    pub(crate) is_admin: bool,
    pub(crate) can_manage_server: bool,
    pub(crate) can_remote_access: bool,
    pub(crate) can_download: bool,
    pub(crate) email: Option<String>,
    pub(crate) email_verified_at: Option<i64>,
    pub(crate) deleted_at: Option<i64>,
    pub(crate) deletion_purge_at: Option<i64>,
    pub(crate) last_login_at: Option<i64>,
    pub(crate) last_activity_at: Option<i64>,
}

pub(crate) struct NewStoredUser<'a> {
    pub(crate) id: &'a str,
    pub(crate) username_normalized: &'a str,
    pub(crate) display_name: &'a str,
    pub(crate) password_hash: &'a str,
    pub(crate) is_admin: bool,
    pub(crate) has_password: bool,
    pub(crate) email: Option<&'a str>,
}

// LUX-654 consumes this versioned contract in the account settings API.
#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UserAccountPreferences {
    pub(crate) theme: String,
    pub(crate) accent_color: String,
    pub(crate) show_media_libraries: bool,
    pub(crate) show_continue_watching: bool,
    pub(crate) audio_language: String,
    pub(crate) subtitle_language: String,
    pub(crate) auto_play_next_episode: bool,
    pub(crate) library_order: Vec<String>,
    pub(crate) played_percent: i64,
    pub(crate) version: i64,
    pub(crate) updated_at: i64,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewUserAccountPreferences<'a> {
    pub(crate) theme: &'a str,
    pub(crate) accent_color: &'a str,
    pub(crate) show_media_libraries: bool,
    pub(crate) show_continue_watching: bool,
    pub(crate) audio_language: &'a str,
    pub(crate) subtitle_language: &'a str,
    pub(crate) auto_play_next_episode: bool,
    pub(crate) library_order: Option<&'a [String]>,
    pub(crate) played_percent: Option<i64>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UserAccountPreferencesCasResult {
    Updated(UserAccountPreferences),
    Conflict,
    UserUnavailable,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UserContentRestrictions {
    pub(crate) rating_system: String,
    pub(crate) maximum_rating: Option<String>,
    pub(crate) allow_unrated: bool,
    pub(crate) allowed_tags: Vec<String>,
    pub(crate) blocked_tags: Vec<String>,
    pub(crate) version: i64,
    pub(crate) updated_at: i64,
}

/// Everything the access layer (and Emby policy DTOs) needs about one user's restrictions.
pub(crate) struct UserAccessSnapshot {
    pub(crate) library_access_mode: String,
    pub(crate) library_ids: Vec<String>,
    pub(crate) restrictions: Option<UserContentRestrictions>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewUserContentRestrictions<'a> {
    pub(crate) rating_system: &'a str,
    pub(crate) maximum_rating: Option<&'a str>,
    pub(crate) allow_unrated: bool,
    pub(crate) allowed_tags: &'a [String],
    pub(crate) blocked_tags: &'a [String],
}

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UserContentRestrictionsCasResult {
    Updated(UserContentRestrictions),
    Conflict,
    UserUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AdminUserStatusFilter {
    All,
    Active,
    Disabled,
    Deleted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AdminUserSortField {
    Created,
    LastLogin,
    LastActivity,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredAdminUserListItem {
    pub(crate) id: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) has_password: bool,
    pub(crate) is_disabled: bool,
    pub(crate) is_admin: bool,
    pub(crate) can_manage_server: bool,
    pub(crate) can_remote_access: bool,
    pub(crate) can_download: bool,
    pub(crate) email: Option<String>,
    pub(crate) email_verified_at: Option<i64>,
    pub(crate) deleted_at: Option<i64>,
    pub(crate) deletion_purge_at: Option<i64>,
    pub(crate) last_login_at: Option<i64>,
    pub(crate) last_activity_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) current_playback_count: i64,
}

// LUX-648 exposes this stored source in administrator user projections.
#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredUserPermissionPresetSource {
    pub(crate) preset_id: String,
    pub(crate) preset_name: String,
    pub(crate) preset_version: i64,
    pub(crate) applied_at: i64,
}

#[derive(Debug)]
pub(crate) struct StoredAccessTokenDevice {
    pub(crate) device_id: String,
    pub(crate) client_name: String,
    pub(crate) device_name: String,
    pub(crate) client_version: String,
}

/// One Emby-route credential: the token's user together with the device identity it was issued to.
///
/// The resolver needs both to apply the device and client rules, and reading them with one JOIN
/// replaces the separate token-to-user and token-to-device lookups that used to run per request.
pub(crate) struct StoredRouteTokenPrincipal {
    pub(crate) user: StoredUser,
    pub(crate) device: StoredAccessTokenDevice,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyLoginSessionSummary {
    pub(crate) id: String,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) device_type: Option<String>,
    pub(crate) client_name: String,
    pub(crate) client_version: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) last_seen_at: Option<i64>,
}

/// Row of every user projection that decodes into [`StoredUser`].
///
/// The permission flags stay `i64` because both backends store them as `BIGINT` 0/1 and the
/// conversion to `bool` happens in [`stored_user`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredUserRow {
    pub(crate) id: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) password_hash: String,
    pub(crate) has_password: i64,
    pub(crate) is_disabled: i64,
    pub(crate) is_admin: i64,
    pub(crate) can_manage_server: i64,
    pub(crate) can_remote_access: i64,
    pub(crate) can_download: i64,
    pub(crate) email: Option<String>,
    pub(crate) email_verified_at: Option<i64>,
    pub(crate) deleted_at: Option<i64>,
    pub(crate) deletion_purge_at: Option<i64>,
    pub(crate) last_login_at: Option<i64>,
    pub(crate) last_activity_at: Option<i64>,
}

pub(crate) fn stored_user(row: sqlx::any::AnyRow) -> Result<StoredUser, sqlx::Error> {
    let row = StoredUserRow::from_row(&row)?;
    Ok(StoredUser {
        id: row.id,
        username_normalized: row.username_normalized,
        display_name: row.display_name,
        password_hash: row.password_hash,
        has_password: row.has_password != 0,
        is_disabled: row.is_disabled != 0,
        is_admin: row.is_admin != 0,
        can_manage_server: row.can_manage_server != 0,
        can_remote_access: row.can_remote_access != 0,
        can_download: row.can_download != 0,
        email: row.email,
        email_verified_at: row.email_verified_at,
        deleted_at: row.deleted_at,
        deletion_purge_at: row.deletion_purge_at,
        last_login_at: row.last_login_at,
        last_activity_at: row.last_activity_at,
    })
}

/// Row of the administrator user list projection that decodes into
/// [`StoredAdminUserListItem`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredAdminUserListItemRow {
    pub(crate) id: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) has_password: i64,
    pub(crate) is_disabled: i64,
    pub(crate) is_admin: i64,
    pub(crate) can_manage_server: i64,
    pub(crate) can_remote_access: i64,
    pub(crate) can_download: i64,
    pub(crate) email: Option<String>,
    pub(crate) email_verified_at: Option<i64>,
    pub(crate) deleted_at: Option<i64>,
    pub(crate) deletion_purge_at: Option<i64>,
    pub(crate) last_login_at: Option<i64>,
    pub(crate) last_activity_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) current_playback_count: i64,
}

pub(crate) fn stored_admin_user_list_item(
    row: sqlx::any::AnyRow,
) -> Result<StoredAdminUserListItem, sqlx::Error> {
    let row = StoredAdminUserListItemRow::from_row(&row)?;
    Ok(StoredAdminUserListItem {
        id: row.id,
        username_normalized: row.username_normalized,
        display_name: row.display_name,
        has_password: row.has_password != 0,
        is_disabled: row.is_disabled != 0,
        is_admin: row.is_admin != 0,
        can_manage_server: row.can_manage_server != 0,
        can_remote_access: row.can_remote_access != 0,
        can_download: row.can_download != 0,
        email: row.email,
        email_verified_at: row.email_verified_at,
        deleted_at: row.deleted_at,
        deletion_purge_at: row.deletion_purge_at,
        last_login_at: row.last_login_at,
        last_activity_at: row.last_activity_at,
        created_at: row.created_at,
        current_playback_count: row.current_playback_count,
    })
}

/// Row of the administrator permission-preset source projection.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredUserPermissionPresetSourceRow {
    pub(crate) preset_id: String,
    pub(crate) preset_name: String,
    pub(crate) preset_version: i64,
    pub(crate) applied_at: i64,
}

// LUX-648 uses this mapping when building administrator user projections.
#[allow(dead_code)]
pub(crate) fn stored_user_permission_preset_source(
    row: sqlx::any::AnyRow,
) -> Result<StoredUserPermissionPresetSource, sqlx::Error> {
    let row = StoredUserPermissionPresetSourceRow::from_row(&row)?;
    Ok(StoredUserPermissionPresetSource {
        preset_id: row.preset_id,
        preset_name: row.preset_name,
        preset_version: row.preset_version,
        applied_at: row.applied_at,
    })
}

pub(crate) struct UpdateUser<'a> {
    pub(crate) display_name: Option<&'a str>,
    pub(crate) password_hash: Option<&'a str>,
    pub(crate) has_password: Option<bool>,
    pub(crate) is_disabled: Option<bool>,
    pub(crate) is_admin: Option<bool>,
    pub(crate) can_manage_server: Option<bool>,
    pub(crate) can_remote_access: Option<bool>,
    pub(crate) can_download: Option<bool>,
}

pub(crate) struct NewAuditEvent<'a> {
    pub(crate) actor_user_id: Option<&'a str>,
    pub(crate) event_type: &'a str,
    pub(crate) target_type: Option<&'a str>,
    pub(crate) target_id: Option<&'a str>,
    pub(crate) metadata_json: &'a str,
}

// LUX-721 wires this persistence contract into the activity event recorder.
#[allow(dead_code)]
pub(crate) struct NewUserActivityEvent<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) actor_user_id: Option<&'a str>,
    pub(crate) event_type: &'a str,
    pub(crate) target_type: Option<&'a str>,
    pub(crate) target_id: Option<&'a str>,
    pub(crate) metadata_json: &'a str,
}

// LUX-742 and LUX-743 connect this device observation contract to successful authentication.
#[allow(dead_code)]
pub(crate) struct NewUserDeviceObservation<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) device_name: Option<&'a str>,
    pub(crate) device_type: Option<&'a str>,
    pub(crate) client_name: &'a str,
    pub(crate) client_version: Option<&'a str>,
    pub(crate) last_remote_ip: Option<&'a str>,
    pub(crate) seen_at: i64,
}

// LUX-745 connects this bounded device page to the administrator user API.
#[allow(dead_code)]
pub(crate) struct UserDevicePageQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StoredUserDevice {
    pub(crate) device_id: String,
    pub(crate) has_active_login: bool,
    pub(crate) device_name: Option<String>,
    pub(crate) device_type: Option<String>,
    pub(crate) client_name: String,
    pub(crate) client_version: Option<String>,
    pub(crate) first_seen_at: i64,
    pub(crate) last_seen_at: i64,
    pub(crate) last_remote_ip: Option<String>,
}

// LUX-755 exposes scope-safe persistence for device, client, and IP rules.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UserAccessBlacklistRuleScope<'a> {
    Global,
    User(&'a str),
}

#[allow(dead_code)]
pub(crate) struct UserAccessBlacklistRulePageQuery<'a> {
    pub(crate) scope: UserAccessBlacklistRuleScope<'a>,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

#[allow(dead_code)]
pub(crate) struct UserAccessBlacklistRuleMatchQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) device_id: Option<&'a str>,
    pub(crate) client_name: Option<&'a str>,
}

#[allow(dead_code)]
pub(crate) struct UserAccessBlacklistIpRuleQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) limit: i64,
}

#[allow(dead_code)]
pub(crate) struct NewUserAccessBlacklistRule<'a> {
    pub(crate) id: &'a str,
    pub(crate) user_id: Option<&'a str>,
    pub(crate) rule_type: &'a str,
    pub(crate) match_value: &'a str,
    pub(crate) is_enabled: bool,
    pub(crate) created_by: Option<&'a str>,
    pub(crate) created_at: i64,
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StoredUserAccessBlacklistRule {
    pub(crate) id: String,
    pub(crate) user_id: Option<String>,
    pub(crate) rule_type: String,
    pub(crate) match_value: String,
    pub(crate) is_enabled: bool,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

// LUX-723 consumes this bounded query contract in the administrator activity API.
#[allow(dead_code)]
pub(crate) struct UserActivityEventQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) event_type: Option<&'a str>,
    pub(crate) from_at: Option<i64>,
    pub(crate) to_at: Option<i64>,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StoredUserActivityEvent {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) actor_user_id: Option<String>,
    pub(crate) event_type: String,
    pub(crate) target_type: Option<String>,
    pub(crate) target_id: Option<String>,
    pub(crate) metadata_json: String,
    pub(crate) occurred_at: i64,
}

#[derive(Debug)]
pub(crate) struct StoredActivityEvent {
    pub(crate) id: String,
    pub(crate) actor_user_id: Option<String>,
    pub(crate) actor_username: Option<String>,
    pub(crate) event_type: String,
    pub(crate) target_type: Option<String>,
    pub(crate) target_id: Option<String>,
    pub(crate) target_title: Option<String>,
    pub(crate) metadata_json: String,
    pub(crate) created_at: i64,
}

#[derive(Debug)]
pub(crate) struct StoredLibrary {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) is_enabled: bool,
    pub(crate) realtime_watch_enabled: bool,
    pub(crate) realtime_metadata_auto_match_enabled: bool,
    pub(crate) incremental_schedule: Option<String>,
    pub(crate) reconciliation_schedule: Option<String>,
    pub(crate) metadata_schedule: Option<String>,
    pub(crate) scan_concurrency: i64,
    pub(crate) probe_concurrency: i64,
    pub(crate) last_scan_at: Option<i64>,
    pub(crate) scraper_id: Option<String>,
    pub(crate) scrapers: Vec<StoredLibraryScraper>,
    pub(crate) chapter_source_id: Option<String>,
    pub(crate) cover_image_path: Option<String>,
    pub(crate) cover_image_content_type: Option<String>,
    pub(crate) cover_image_size: Option<i64>,
    pub(crate) cover_image_tag: Option<String>,
    pub(crate) media_strategy_json: Option<String>,
}

#[derive(Debug)]
pub(crate) struct StoredLibraryIdentity {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) root_paths: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredLibraryDeletionJob {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) library_name: String,
    pub(crate) status: String,
    pub(crate) stage: String,
    pub(crate) processed_count: i64,
    pub(crate) error_code: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredLibraryScraper {
    pub(crate) scraper_id: String,
    pub(crate) position: i64,
    pub(crate) role: String,
}

#[derive(Debug)]
pub(crate) struct StoredScheduledTaskConfig {
    pub(crate) owner_type: String,
    pub(crate) owner_id: String,
    pub(crate) task_type: String,
    pub(crate) plan_id: Option<String>,
    pub(crate) task_name: String,
    pub(crate) task_description: String,
    pub(crate) source_type: String,
    pub(crate) plugin_id: Option<String>,
    pub(crate) cron_or_interval: Option<String>,
    pub(crate) is_enabled: bool,
    pub(crate) resource_limit_json: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) library_name: Option<String>,
}

#[derive(Debug)]
pub(crate) struct StoredScheduledTaskPlan {
    pub(crate) id: String,
    pub(crate) task_type: String,
    pub(crate) plan_name: String,
    pub(crate) task_name: String,
    pub(crate) task_description: String,
    pub(crate) source_type: String,
    pub(crate) plugin_id: Option<String>,
    pub(crate) cron_or_interval: Option<String>,
    pub(crate) is_enabled: bool,
    pub(crate) resource_limit_json: String,
    pub(crate) scope_type: String,
    pub(crate) is_default: bool,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) libraries: Vec<StoredScheduledTaskPlanLibrary>,
}

#[derive(Debug)]
pub(crate) struct StoredScheduledTaskPlanLibrary {
    pub(crate) id: String,
    pub(crate) name: String,
}

#[derive(Debug)]
pub(crate) struct StoredNotificationDestination {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) enabled: bool,
    pub(crate) allow_private_network: bool,
    pub(crate) event_types_json: String,
    pub(crate) payload_format: String,
    pub(crate) provider_plugin_id: String,
    pub(crate) provider_config_json: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) struct NewNotificationDestination<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) url: &'a str,
    pub(crate) enabled: bool,
    pub(crate) allow_private_network: bool,
    pub(crate) event_types_json: &'a str,
    pub(crate) payload_format: &'a str,
    pub(crate) provider_plugin_id: &'a str,
    pub(crate) provider_config_json: &'a str,
}

pub(crate) struct UpdateNotificationDestination<'a> {
    pub(crate) name: Option<&'a str>,
    pub(crate) url: Option<&'a str>,
    pub(crate) enabled: Option<bool>,
    pub(crate) allow_private_network: Option<bool>,
    pub(crate) event_types_json: Option<&'a str>,
    pub(crate) payload_format: Option<&'a str>,
    pub(crate) provider_plugin_id: Option<&'a str>,
    pub(crate) provider_config_json: Option<&'a str>,
}

#[derive(Debug)]
pub(crate) struct StoredNotificationDelivery {
    pub(crate) id: String,
    pub(crate) event_id: String,
    pub(crate) destination_id: String,
    pub(crate) status: String,
    pub(crate) attempt_count: i64,
    pub(crate) next_attempt_at: i64,
    pub(crate) last_http_status: Option<i64>,
    pub(crate) last_error: Option<String>,
    pub(crate) delivered_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) event_type: String,
    pub(crate) payload_json: String,
    pub(crate) destination_name: String,
    pub(crate) destination_url: String,
    pub(crate) allow_private_network: bool,
    pub(crate) provider_plugin_id: String,
    pub(crate) provider_config_json: String,
}

pub(crate) struct NewNotificationEvent<'a> {
    pub(crate) id: &'a str,
    pub(crate) event_type: &'a str,
    pub(crate) schema_version: i64,
    pub(crate) occurred_at: i64,
    pub(crate) dedupe_key: &'a str,
    pub(crate) payload_json: &'a str,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredLibraryRoot {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) canonical_path: String,
    pub(crate) display_path: String,
    pub(crate) is_available: bool,
    pub(crate) is_writable: bool,
    pub(crate) last_checked_at: i64,
    pub(crate) unavailable_since: Option<i64>,
    pub(crate) scan_cursor: Option<String>,
}

/// Row of the scheduled task config projections that decode into
/// [`StoredScheduledTaskConfig`].
///
/// The library name is a nullable column because the query joins the owner library with a
/// `LEFT JOIN` to keep `GLOBAL` owners decodable.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredScheduledTaskConfigRow {
    pub(crate) owner_type: String,
    pub(crate) owner_id: String,
    pub(crate) task_type: String,
    pub(crate) plan_id: Option<String>,
    pub(crate) task_name: String,
    pub(crate) task_description: String,
    pub(crate) source_type: String,
    pub(crate) plugin_id: Option<String>,
    pub(crate) cron_or_interval: Option<String>,
    pub(crate) is_enabled: i64,
    pub(crate) resource_limit_json: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) library_name: Option<String>,
}

pub(crate) fn stored_scheduled_task(
    row: sqlx::any::AnyRow,
) -> Result<StoredScheduledTaskConfig, sqlx::Error> {
    let row = StoredScheduledTaskConfigRow::from_row(&row)?;
    Ok(StoredScheduledTaskConfig {
        owner_type: row.owner_type,
        owner_id: row.owner_id,
        task_type: row.task_type,
        plan_id: row.plan_id,
        task_name: row.task_name,
        task_description: row.task_description,
        source_type: row.source_type,
        plugin_id: row.plugin_id,
        cron_or_interval: row.cron_or_interval,
        is_enabled: row.is_enabled != 0,
        resource_limit_json: row.resource_limit_json,
        created_at: row.created_at,
        updated_at: row.updated_at,
        library_name: row.library_name,
    })
}

/// Row of the scheduled task plan projection. The attached libraries are loaded separately by
/// `load_scheduled_task_plan_libraries`, so they are not part of this row.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredScheduledTaskPlanRow {
    pub(crate) id: String,
    pub(crate) task_type: String,
    pub(crate) plan_name: String,
    pub(crate) task_name: String,
    pub(crate) task_description: String,
    pub(crate) source_type: String,
    pub(crate) plugin_id: Option<String>,
    pub(crate) cron_or_interval: Option<String>,
    pub(crate) is_enabled: i64,
    pub(crate) resource_limit_json: String,
    pub(crate) scope_type: String,
    pub(crate) is_default: i64,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_scheduled_task_plan(
    row: sqlx::any::AnyRow,
) -> Result<StoredScheduledTaskPlan, sqlx::Error> {
    let row = StoredScheduledTaskPlanRow::from_row(&row)?;
    Ok(StoredScheduledTaskPlan {
        id: row.id,
        task_type: row.task_type,
        plan_name: row.plan_name,
        task_name: row.task_name,
        task_description: row.task_description,
        source_type: row.source_type,
        plugin_id: row.plugin_id,
        cron_or_interval: row.cron_or_interval,
        is_enabled: row.is_enabled != 0,
        resource_limit_json: row.resource_limit_json,
        scope_type: row.scope_type,
        is_default: row.is_default != 0,
        created_at: row.created_at,
        updated_at: row.updated_at,
        libraries: Vec::new(),
    })
}

/// Row of the notification destination projections.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredNotificationDestinationRow {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) enabled: i64,
    pub(crate) allow_private_network: i64,
    pub(crate) event_types_json: String,
    pub(crate) payload_format: String,
    pub(crate) provider_plugin_id: String,
    pub(crate) provider_config_json: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_notification_destination(
    row: sqlx::any::AnyRow,
) -> Result<StoredNotificationDestination, sqlx::Error> {
    let row = StoredNotificationDestinationRow::from_row(&row)?;
    Ok(StoredNotificationDestination {
        id: row.id,
        name: row.name,
        url: row.url,
        enabled: row.enabled != 0,
        allow_private_network: row.allow_private_network != 0,
        event_types_json: row.event_types_json,
        payload_format: row.payload_format,
        provider_plugin_id: row.provider_plugin_id,
        provider_config_json: row.provider_config_json,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

/// Row of the notification delivery projections.
///
/// The destination is joined in, so its `name`/`url` columns decode into the delivery's
/// `destination_name`/`destination_url` fields.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredNotificationDeliveryRow {
    pub(crate) id: String,
    pub(crate) event_id: String,
    pub(crate) destination_id: String,
    pub(crate) status: String,
    pub(crate) attempt_count: i64,
    pub(crate) next_attempt_at: i64,
    pub(crate) last_http_status: Option<i64>,
    pub(crate) last_error: Option<String>,
    pub(crate) delivered_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) event_type: String,
    pub(crate) payload_json: String,
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) allow_private_network: i64,
    pub(crate) provider_plugin_id: String,
    pub(crate) provider_config_json: String,
}

pub(crate) fn stored_notification_delivery(
    row: sqlx::any::AnyRow,
) -> Result<StoredNotificationDelivery, sqlx::Error> {
    let row = StoredNotificationDeliveryRow::from_row(&row)?;
    Ok(StoredNotificationDelivery {
        id: row.id,
        event_id: row.event_id,
        destination_id: row.destination_id,
        status: row.status,
        attempt_count: row.attempt_count,
        next_attempt_at: row.next_attempt_at,
        last_http_status: row.last_http_status,
        last_error: row.last_error,
        delivered_at: row.delivered_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
        event_type: row.event_type,
        payload_json: row.payload_json,
        destination_name: row.name,
        destination_url: row.url,
        allow_private_network: row.allow_private_network != 0,
        provider_plugin_id: row.provider_plugin_id,
        provider_config_json: row.provider_config_json,
    })
}
