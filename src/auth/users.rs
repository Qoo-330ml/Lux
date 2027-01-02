use crate::{
    auth::password::{PasswordError, PasswordService},
    domain::ids::UserId,
    storage::{
        AdminUserSortField, AdminUserStatusFilter, ClearUserDisabledOutcome, Database,
        NewStoredUser, NewStoredUserPermissions, StorageError, StoredAdminUserListItem,
        StoredUserPermissionPresetSource, UpdateUser, UserPlaybackPolicy,
    },
};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum serialized size of a single Emby DisplayPreferences JSON document.
pub const MAX_EMBY_DISPLAY_PREFERENCES_BYTES: usize = 32 * 1024;
/// Maximum stored Emby DisplayPreferences documents retained per user.
pub const MAX_EMBY_DISPLAY_PREFERENCES_PER_USER: i64 = 128;
const MAX_EMBY_DISPLAY_PREFERENCES_KEY_CHARS: usize = 128;

fn normalize_emby_display_preferences_client(client: &str) -> Option<String> {
    let normalized = client.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized.chars().count() > MAX_EMBY_DISPLAY_PREFERENCES_KEY_CHARS
    {
        None
    } else {
        Some(normalized)
    }
}

fn normalize_emby_display_preferences_id(id: &str) -> Option<String> {
    let normalized = id.trim();
    if normalized.is_empty() || normalized.chars().count() > MAX_EMBY_DISPLAY_PREFERENCES_KEY_CHARS
    {
        None
    } else {
        Some(normalized.to_owned())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserRecord {
    pub id: UserId,
    pub username_normalized: String,
    pub display_name: String,
    pub has_password: bool,
    pub is_disabled: bool,
    pub disabled_reason: String,
    pub disabled_message: String,
    pub disabled_at: Option<i64>,
    pub is_admin: bool,
    pub can_manage_server: bool,
    pub can_remote_access: bool,
    pub can_download: bool,
    pub last_login_at: Option<i64>,
    pub last_activity_at: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminUserProfile {
    pub user: UserRecord,
    pub email: Option<String>,
    pub email_verified_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub deletion_purge_at: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AdminUserListEntry {
    pub user: UserRecord,
    pub email: Option<String>,
    pub email_verified_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub deletion_purge_at: Option<i64>,
    pub created_at: i64,
    pub current_playback_count: i64,
    pub preset_source: Option<StoredUserPermissionPresetSource>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AdminUserPage {
    pub entries: Vec<AdminUserListEntry>,
    pub page: i64,
    pub page_size: i64,
    pub total_count: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthenticationPrincipal {
    User(UserRecord),
    SharedAdminApiKey,
}

impl AuthenticationPrincipal {
    pub fn user(&self) -> Option<&UserRecord> {
        match self {
            Self::User(user) => Some(user),
            Self::SharedAdminApiKey => None,
        }
    }

    pub fn user_id(&self) -> Option<UserId> {
        self.user().map(|user| user.id)
    }

    pub const fn is_admin(&self) -> bool {
        match self {
            Self::User(user) => user.is_admin,
            Self::SharedAdminApiKey => true,
        }
    }

    pub const fn can_manage_server(&self) -> bool {
        match self {
            Self::User(user) => user.can_manage_server,
            Self::SharedAdminApiKey => true,
        }
    }

    pub const fn can_remote_access(&self) -> bool {
        match self {
            Self::User(user) => user.can_remote_access,
            Self::SharedAdminApiKey => true,
        }
    }

    pub const fn can_download(&self) -> bool {
        match self {
            Self::User(user) => user.can_download,
            Self::SharedAdminApiKey => true,
        }
    }
}

#[derive(Clone)]
pub struct UserStore {
    database: Database,
    passwords: PasswordService,
}

impl UserStore {
    pub fn new(database: Database) -> Result<Self, PasswordError> {
        Ok(Self {
            database,
            passwords: PasswordService::new()?,
        })
    }

    pub async fn create_user(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
        is_admin: bool,
    ) -> Result<UserRecord, UserStoreError> {
        self.create_user_with_email(username, display_name, password, is_admin, None)
            .await
    }

    pub async fn create_user_with_email(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
        is_admin: bool,
        email: Option<&str>,
    ) -> Result<UserRecord, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        let display_name = normalized_display_name(display_name, &username_normalized);
        let email = email.map(normalize_email).transpose()?;
        let password_hash = self.passwords.hash_password(password).await?;
        let id = UserId::new();
        let id_string = id.to_string();

        self.database
            .insert_user_with_email(NewStoredUser {
                id: &id_string,
                username_normalized: &username_normalized,
                display_name: &display_name,
                password_hash: &password_hash,
                is_admin,
                has_password: true,
                email: email.as_deref(),
            })
            .await?;

        Ok(UserRecord {
            id,
            username_normalized,
            display_name,
            has_password: true,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin,
            can_manage_server: is_admin,
            can_remote_access: is_admin,
            can_download: false,
            last_login_at: None,
            last_activity_at: None,
        })
    }

    pub(crate) async fn create_user_with_email_and_permission_snapshot(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
        is_admin: bool,
        email: Option<&str>,
        permissions: NewStoredUserPermissions<'_>,
    ) -> Result<UserRecord, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        let display_name = normalized_display_name(display_name, &username_normalized);
        let email = email.map(normalize_email).transpose()?;
        let password_hash = self.passwords.hash_password(password).await?;
        let id = UserId::new();
        let id_string = id.to_string();

        self.database
            .insert_user_with_email_and_permissions(
                NewStoredUser {
                    id: &id_string,
                    username_normalized: &username_normalized,
                    display_name: &display_name,
                    password_hash: &password_hash,
                    is_admin,
                    has_password: true,
                    email: email.as_deref(),
                },
                permissions,
            )
            .await?;

        Ok(UserRecord {
            id,
            username_normalized,
            display_name,
            has_password: true,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin,
            can_manage_server: is_admin,
            can_remote_access: is_admin,
            can_download: permissions.can_download,
            last_login_at: None,
            last_activity_at: None,
        })
    }

    pub async fn create_user_without_password(
        &self,
        username: &str,
        display_name: &str,
        is_admin: bool,
    ) -> Result<UserRecord, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        let display_name = normalized_display_name(display_name, &username_normalized);
        let placeholder = format!("lux-unset-password-{}", UserId::new());
        let password_hash = self.passwords.hash_password(&placeholder).await?;
        let id = UserId::new();

        self.database
            .insert_user(
                &id.to_string(),
                &username_normalized,
                &display_name,
                &password_hash,
                is_admin,
                false,
            )
            .await?;

        Ok(UserRecord {
            id,
            username_normalized,
            display_name,
            has_password: false,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin,
            can_manage_server: is_admin,
            can_remote_access: is_admin,
            can_download: false,
            last_login_at: None,
            last_activity_at: None,
        })
    }

    pub(crate) async fn create_user_without_password_with_permission_snapshot(
        &self,
        username: &str,
        display_name: &str,
        is_admin: bool,
        permissions: NewStoredUserPermissions<'_>,
    ) -> Result<UserRecord, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        let display_name = normalized_display_name(display_name, &username_normalized);
        let placeholder = format!("lux-unset-password-{}", UserId::new());
        let password_hash = self.passwords.hash_password(&placeholder).await?;
        let id = UserId::new();
        let id_string = id.to_string();

        self.database
            .insert_user_with_email_and_permissions(
                NewStoredUser {
                    id: &id_string,
                    username_normalized: &username_normalized,
                    display_name: &display_name,
                    password_hash: &password_hash,
                    is_admin,
                    has_password: false,
                    email: None,
                },
                permissions,
            )
            .await?;

        Ok(UserRecord {
            id,
            username_normalized,
            display_name,
            has_password: false,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin,
            can_manage_server: is_admin,
            can_remote_access: is_admin,
            can_download: permissions.can_download,
            last_login_at: None,
            last_activity_at: None,
        })
    }

    pub async fn has_users(&self) -> Result<bool, UserStoreError> {
        Ok(self.database.has_users().await?)
    }

    pub async fn list_users(&self) -> Result<Vec<UserRecord>, UserStoreError> {
        self.database
            .list_users()
            .await?
            .into_iter()
            .map(user_record)
            .collect()
    }

    pub async fn list_all_users(&self) -> Result<Vec<UserRecord>, UserStoreError> {
        self.database
            .list_all_users()
            .await?
            .into_iter()
            .map(user_record)
            .collect()
    }

    pub(crate) async fn list_users_paginated(
        &self,
        search: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<UserRecord>, i64), UserStoreError> {
        let (stored, total) = self
            .database
            .list_users_paginated(search, offset, limit)
            .await?;
        let users = stored
            .into_iter()
            .map(user_record)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((users, total))
    }

    pub(crate) async fn list_admin_users(
        &self,
        status: AdminUserStatusFilter,
        search: Option<&str>,
        sort_by: AdminUserSortField,
        descending: bool,
        page: i64,
        page_size: i64,
    ) -> Result<AdminUserPage, UserStoreError> {
        let page = page.max(1);
        let page_size = page_size.clamp(1, 100);
        let offset = page.saturating_sub(1).saturating_mul(page_size);
        let (stored, total_count) = self
            .database
            .query_admin_users(status, search, sort_by, descending, page_size, offset)
            .await?;
        let user_ids = stored
            .iter()
            .map(|user| user.id.clone())
            .collect::<Vec<_>>();
        let preset_sources = self
            .database
            .user_permission_preset_sources(&user_ids)
            .await?;
        let entries = stored
            .into_iter()
            .map(|stored| {
                let preset_source = preset_sources.get(&stored.id).cloned();
                admin_user_list_entry(stored, preset_source)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(AdminUserPage {
            entries,
            page,
            page_size,
            total_count,
        })
    }

    pub async fn find_by_id(&self, user_id: &str) -> Result<Option<UserRecord>, UserStoreError> {
        self.database
            .find_user_by_id(user_id)
            .await?
            .map(user_record)
            .transpose()
    }

    pub(crate) async fn find_admin_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<AdminUserListEntry>, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        let Some(stored) = self.database.find_admin_user_by_id(user_id).await? else {
            return Ok(None);
        };
        let preset_source = self.database.user_permission_preset_source(user_id).await?;
        admin_user_list_entry(stored, preset_source).map(Some)
    }

    pub async fn find_admin_profile_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<AdminUserProfile>, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        let Some(stored) = self.database.find_user_by_id(user_id).await? else {
            return Ok(None);
        };
        admin_user_profile(stored).map(Some)
    }

    pub(crate) async fn get_playback_policy(
        &self,
        user_id: &str,
    ) -> Result<Option<UserPlaybackPolicy>, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        let Some(profile) = self.find_admin_profile_by_id(user_id).await? else {
            return Ok(None);
        };
        if profile.deleted_at.is_some() {
            return Ok(None);
        }
        self.database
            .get_user_playback_policy(user_id)
            .await
            .map_err(UserStoreError::from)
    }

    pub(crate) async fn update_playback_policy(
        &self,
        user_id: &str,
        policy: UserPlaybackPolicy,
    ) -> Result<bool, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        if policy.max_simultaneous_playbacks < 0 {
            return Err(UserStoreError::InvalidPlaybackPolicy);
        }
        self.database
            .update_user_playback_policy(user_id, policy)
            .await
            .map_err(UserStoreError::from)
    }

    pub async fn find_by_username(
        &self,
        username: &str,
    ) -> Result<Option<UserRecord>, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        self.database
            .find_user_by_username(&username_normalized)
            .await?
            .map(user_record)
            .transpose()
    }

    pub(crate) async fn list_by_normalized_usernames(
        &self,
        usernames: &[String],
    ) -> Result<Vec<UserRecord>, UserStoreError> {
        self.database
            .list_users_by_normalized_usernames(usernames)
            .await?
            .into_iter()
            .map(user_record)
            .collect()
    }

    pub async fn update_user(
        &self,
        user_id: &str,
        update: UserUpdate<'_>,
    ) -> Result<Option<UserRecord>, UserStoreError> {
        Ok(self
            .update_user_with_hls_session_ids(user_id, update)
            .await?
            .map(|(user, _)| user))
    }

    pub(crate) async fn update_user_with_hls_session_ids(
        &self,
        user_id: &str,
        update: UserUpdate<'_>,
    ) -> Result<Option<(UserRecord, Vec<String>)>, UserStoreError> {
        let password_hash = match update.password.filter(|password| !password.is_empty()) {
            Some(password) => Some(self.passwords.hash_password(password).await?),
            None => None,
        };
        let password_changed = password_hash.is_some();
        let updated = match self
            .database
            .update_user_with_hls_session_ids(
                user_id,
                UpdateUser {
                    display_name: update.display_name,
                    password_hash: password_hash.as_deref(),
                    has_password: password_hash.as_ref().map(|_| true),
                    is_disabled: update.is_disabled,
                    disabled_reason: update.disabled_reason,
                    disabled_message: update.disabled_message,
                    is_admin: update.is_admin,
                    can_manage_server: update.can_manage_server,
                    can_remote_access: update.can_remote_access,
                    can_download: update.can_download,
                },
            )
            .await
        {
            Ok(updated) => updated,
            Err(StorageError::LastManager) => return Err(UserStoreError::LastManager),
            Err(error) => return Err(UserStoreError::Storage(error)),
        };
        if password_changed && updated.is_some() {
            // Administrative password resets must also invalidate the target's existing
            // sessions and Emby tokens.
            self.database
                .revoke_all_web_sessions_for_user(user_id, None)
                .await?;
            self.database
                .revoke_all_access_tokens_for_user(user_id)
                .await?;
        }
        updated
            .map(|(user, session_ids)| user_record(user).map(|user| (user, session_ids)))
            .transpose()
    }

    pub(crate) async fn set_user_disabled_if_not_other_reason(
        &self,
        user_id: &str,
        reason: &str,
        message: &str,
    ) -> Result<bool, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        match self
            .database
            .set_user_disabled_if_not_other_reason(user_id, reason, message)
            .await
        {
            Ok(updated) => Ok(updated),
            Err(StorageError::LastManager) => Err(UserStoreError::LastManager),
            Err(error) => Err(UserStoreError::Storage(error)),
        }
    }

    pub(crate) async fn clear_user_disabled_if_reason(
        &self,
        user_id: &str,
        expected_reason: &str,
    ) -> Result<ClearUserDisabledOutcome, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        Ok(self
            .database
            .clear_user_disabled_if_reason(user_id, expected_reason)
            .await?)
    }

    pub(crate) async fn list_disabled_users(
        &self,
        reason_filter: Option<&str>,
    ) -> Result<Vec<UserRecord>, UserStoreError> {
        self.database
            .list_disabled_users(reason_filter)
            .await?
            .into_iter()
            .map(user_record)
            .collect()
    }

    pub async fn update_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        email: Option<Option<&str>>,
    ) -> Result<Option<AdminUserProfile>, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        let display_name = display_name
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let email = email
            .map(|email| email.map(normalize_email).transpose())
            .transpose()?;
        let Some(stored) = self
            .database
            .update_user_profile(
                user_id,
                display_name,
                email.as_ref().map(|email| email.as_deref()),
            )
            .await?
        else {
            return Ok(None);
        };
        admin_user_profile(stored).map(Some)
    }

    pub(crate) async fn update_admin_user_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        email: Option<Option<&str>>,
    ) -> Result<Option<AdminUserListEntry>, UserStoreError> {
        if self
            .update_profile(user_id, display_name, email)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        self.find_admin_user_by_id(user_id).await
    }

    pub async fn change_password(
        &self,
        user_id: &UserId,
        current_password: &str,
        new_password: &str,
        keep_session_token_hash: Option<&[u8]>,
        keep_access_token_hash: Option<&[u8]>,
    ) -> Result<bool, UserStoreError> {
        let user_id = user_id.to_string();
        let Some(stored) = self.database.find_user_by_id(&user_id).await? else {
            return Ok(false);
        };
        let current_password_matches = self
            .passwords
            .verify_password(Some(stored.password_hash.as_str()), current_password)
            .await?;
        if stored.is_disabled || !stored.has_password || !current_password_matches {
            return Ok(false);
        }

        let password_hash = self.passwords.hash_password(new_password).await?;
        let updated = self
            .database
            .update_user(
                &user_id,
                UpdateUser {
                    display_name: None,
                    password_hash: Some(&password_hash),
                    has_password: Some(true),
                    is_disabled: None,
                    disabled_reason: None,
                    disabled_message: None,
                    is_admin: None,
                    can_manage_server: None,
                    can_remote_access: None,
                    can_download: None,
                },
            )
            .await?;
        if updated.is_some() {
            // A password change must invalidate credentials that were issued for the old one;
            // the caller keeps its own session/token so the active client is not logged out mid-flow.
            self.database
                .revoke_all_web_sessions_for_user(&user_id, keep_session_token_hash)
                .await?;
            self.database
                .revoke_all_access_tokens_for_user_except(&user_id, keep_access_token_hash)
                .await?;
        }
        Ok(updated.is_some())
    }

    pub async fn delete_user(&self, user_id: &str) -> Result<bool, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        match self.database.delete_user(user_id).await {
            Ok(deleted) => Ok(deleted),
            Err(StorageError::LastManager) => Err(UserStoreError::LastManager),
            Err(error) => Err(UserStoreError::Storage(error)),
        }
    }

    pub async fn soft_delete_user(
        &self,
        user_id: &str,
    ) -> Result<Option<Vec<String>>, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        match self.database.soft_delete_user(user_id).await {
            Ok(deleted) => Ok(deleted),
            Err(StorageError::LastManager) => Err(UserStoreError::LastManager),
            Err(error) => Err(UserStoreError::Storage(error)),
        }
    }

    pub async fn restore_deleted_user(&self, user_id: &str) -> Result<bool, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        Ok(self.database.restore_deleted_user(user_id).await?)
    }

    pub async fn purge_deleted_user(&self, user_id: &str) -> Result<bool, UserStoreError> {
        if user_id.parse::<UserId>().is_err() {
            return Err(UserStoreError::InvalidUserId(user_id.to_owned()));
        }
        Ok(self.database.purge_deleted_user(user_id).await?)
    }

    pub async fn create_initial_admin(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<UserRecord, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        let display_name = normalized_display_name(display_name, &username_normalized);
        let password_hash = self.passwords.hash_password(password).await?;
        let id = UserId::new();
        let inserted = self
            .database
            .insert_initial_user(
                &id.to_string(),
                &username_normalized,
                &display_name,
                &password_hash,
            )
            .await?;
        if !inserted {
            return Err(UserStoreError::SetupAlreadyCompleted);
        }

        Ok(UserRecord {
            id,
            username_normalized,
            display_name,
            has_password: true,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin: true,
            can_manage_server: true,
            can_remote_access: true,
            can_download: false,
            last_login_at: None,
            last_activity_at: None,
        })
    }

    pub async fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<UserRecord>, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        let stored = self
            .database
            .find_user_by_username(&username_normalized)
            .await?;
        self.authenticate_stored_user(stored, password).await
    }

    pub(crate) async fn find_emby_authentication_target_id(
        &self,
        username: &str,
    ) -> Result<Option<String>, UserStoreError> {
        Ok(self
            .find_stored_emby_authentication_target(username)
            .await?
            .map(|user| user.id))
    }

    pub(crate) async fn authenticate_emby_name(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<UserRecord>, UserStoreError> {
        let stored = self
            .find_stored_emby_authentication_target(username)
            .await?;
        self.authenticate_stored_user(stored, password).await
    }

    pub(crate) async fn authenticate_by_id(
        &self,
        user_id: &str,
        password: &str,
    ) -> Result<Option<UserRecord>, UserStoreError> {
        let stored = self.database.find_user_by_id(user_id).await?;
        self.authenticate_stored_user(stored, password).await
    }

    async fn authenticate_stored_user(
        &self,
        stored: Option<crate::storage::StoredUser>,
        password: &str,
    ) -> Result<Option<UserRecord>, UserStoreError> {
        let stored_hash = stored.as_ref().map(|user| user.password_hash.as_str());
        let password_matches = self
            .passwords
            .verify_password(stored_hash, password)
            .await?;

        let Some(stored) = stored else {
            return Ok(None);
        };
        if !stored.has_password || !password_matches || stored.is_disabled {
            return Ok(None);
        }
        self.database.mark_user_logged_in(&stored.id).await?;
        let last_login_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok());

        let id = stored
            .id
            .parse()
            .map_err(|error: uuid::Error| UserStoreError::InvalidUserId(error.to_string()))?;
        Ok(Some(UserRecord {
            id,
            username_normalized: stored.username_normalized,
            display_name: stored.display_name,
            has_password: stored.has_password,
            is_disabled: stored.is_disabled,
            disabled_reason: stored.disabled_reason,
            disabled_message: stored.disabled_message,
            disabled_at: stored.disabled_at,
            is_admin: stored.is_admin,
            can_manage_server: stored.can_manage_server,
            can_remote_access: stored.can_remote_access,
            can_download: stored.can_download,
            last_login_at,
            last_activity_at: stored.last_activity_at,
        }))
    }

    pub async fn set_emby_configuration(
        &self,
        user_id: &str,
        configuration_json: &str,
    ) -> Result<(), UserStoreError> {
        self.database
            .set_user_emby_configuration(user_id, configuration_json)
            .await?;
        Ok(())
    }

    pub async fn find_emby_display_preferences(
        &self,
        user_id: &str,
        client: &str,
        display_preferences_id: &str,
    ) -> Result<Option<String>, UserStoreError> {
        let Some(client) = normalize_emby_display_preferences_client(client) else {
            return Err(UserStoreError::InvalidDisplayPreferences);
        };
        let Some(display_preferences_id) =
            normalize_emby_display_preferences_id(display_preferences_id)
        else {
            return Err(UserStoreError::InvalidDisplayPreferences);
        };
        self.database
            .find_user_emby_display_preferences(user_id, &client, &display_preferences_id)
            .await
            .map_err(UserStoreError::Storage)
    }

    pub async fn set_emby_display_preferences(
        &self,
        user_id: &str,
        client: &str,
        display_preferences_id: &str,
        preferences_json: &str,
    ) -> Result<(), UserStoreError> {
        let Some(client) = normalize_emby_display_preferences_client(client) else {
            return Err(UserStoreError::InvalidDisplayPreferences);
        };
        let Some(display_preferences_id) =
            normalize_emby_display_preferences_id(display_preferences_id)
        else {
            return Err(UserStoreError::InvalidDisplayPreferences);
        };
        if preferences_json.len() > MAX_EMBY_DISPLAY_PREFERENCES_BYTES {
            return Err(UserStoreError::InvalidDisplayPreferences);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or(0);
        self.database
            .upsert_user_emby_display_preferences(
                user_id,
                &client,
                &display_preferences_id,
                preferences_json,
                now,
                MAX_EMBY_DISPLAY_PREFERENCES_PER_USER,
            )
            .await
            .map_err(UserStoreError::Storage)
    }

    pub(crate) async fn list_admin_devices_page(
        &self,
        user_id_filter: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<crate::storage::StoredAdminDevice>, i64), UserStoreError> {
        self.database
            .list_all_devices_page(user_id_filter, offset, limit)
            .await
            .map_err(UserStoreError::Storage)
    }

    pub(crate) async fn find_admin_device_by_id(
        &self,
        device_id: &str,
    ) -> Result<Option<crate::storage::StoredAdminDevice>, UserStoreError> {
        self.database
            .find_admin_device_by_id(device_id)
            .await
            .map_err(UserStoreError::Storage)
    }

    pub(crate) async fn delete_device_and_revoke_tokens(
        &self,
        device_id: &str,
    ) -> Result<bool, UserStoreError> {
        self.database
            .delete_device_and_revoke_tokens(device_id)
            .await
            .map_err(UserStoreError::Storage)
    }

    async fn find_stored_emby_authentication_target(
        &self,
        username: &str,
    ) -> Result<Option<crate::storage::StoredUser>, UserStoreError> {
        let username_normalized = normalize_username(username)?;
        if let Some(user) = self
            .database
            .find_user_by_username(&username_normalized)
            .await?
        {
            return Ok(Some(user));
        }
        let mut matching_display_names = self
            .database
            .find_users_by_display_name_exact(username.trim())
            .await?;
        if matching_display_names.len() == 1 {
            Ok(Some(matching_display_names.remove(0)))
        } else {
            Ok(None)
        }
    }
}

/// The one normalization shared by stored usernames, username lookups and login rate-limit keys.
///
/// Every path that decides "which account is this" must fold the same way: a limiter that used
/// ASCII-only lowercasing while lookups used Unicode lowercasing would keep one failure budget
/// per spelling of the same account (`Ädmin` and `ädmin`), which defeats brute-force protection
/// without changing which account the password is checked against. The rule is therefore the
/// stored form itself - trim plus Unicode lowercasing - and deliberately no NFKC/NFC folding,
/// because that would silently change existing usernames.
pub fn normalize_login_identity(value: &str) -> String {
    value.trim().to_lowercase()
}

fn normalize_username(username: &str) -> Result<String, UserStoreError> {
    let normalized = normalize_login_identity(username);
    if normalized.is_empty() || normalized.chars().count() > 128 {
        return Err(UserStoreError::InvalidUsername);
    }
    Ok(normalized)
}

fn normalized_display_name(display_name: &str, username_normalized: &str) -> String {
    let display_name = display_name.trim();
    if display_name.is_empty() {
        username_normalized.to_owned()
    } else {
        display_name.to_owned()
    }
}

fn normalize_email(email: &str) -> Result<String, UserStoreError> {
    let email = email.trim().to_lowercase();
    let Some((local, domain)) = email.split_once('@') else {
        return Err(UserStoreError::InvalidEmail);
    };
    if email.chars().count() > 254
        || email.matches('@').count() != 1
        || local.is_empty()
        || local.chars().count() > 64
        || domain.len() < 3
        || !domain.contains('.')
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || email.chars().any(char::is_whitespace)
    {
        return Err(UserStoreError::InvalidEmail);
    }
    Ok(email)
}

#[derive(Debug)]
pub enum UserStoreError {
    InvalidUsername,
    InvalidEmail,
    InvalidPlaybackPolicy,
    InvalidDisplayPreferences,
    InvalidUserId(String),
    SetupAlreadyCompleted,
    Password(PasswordError),
    Storage(StorageError),
    LastManager,
}

impl From<PasswordError> for UserStoreError {
    fn from(error: PasswordError) -> Self {
        Self::Password(error)
    }
}

impl From<StorageError> for UserStoreError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl std::fmt::Display for UserStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUsername => formatter.write_str("username must be 1-128 characters"),
            Self::InvalidEmail => formatter.write_str("email address is invalid"),
            Self::InvalidPlaybackPolicy => {
                formatter.write_str("simultaneous playback limit cannot be negative")
            }
            Self::InvalidDisplayPreferences => {
                formatter.write_str("display preferences key or payload is invalid")
            }
            Self::InvalidUserId(error) => write!(formatter, "stored user ID is invalid: {error}"),
            Self::SetupAlreadyCompleted => {
                formatter.write_str("initial setup has already completed")
            }
            Self::Password(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
            Self::LastManager => {
                formatter.write_str("at least one active server manager is required")
            }
        }
    }
}

impl std::error::Error for UserStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Password(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::InvalidUsername
            | Self::InvalidEmail
            | Self::InvalidPlaybackPolicy
            | Self::InvalidDisplayPreferences
            | Self::InvalidUserId(_)
            | Self::SetupAlreadyCompleted
            | Self::LastManager => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UserUpdate<'a> {
    pub display_name: Option<&'a str>,
    pub password: Option<&'a str>,
    pub is_disabled: Option<bool>,
    pub disabled_reason: Option<&'a str>,
    pub disabled_message: Option<&'a str>,
    pub is_admin: Option<bool>,
    pub can_manage_server: Option<bool>,
    pub can_remote_access: Option<bool>,
    pub can_download: Option<bool>,
}

fn user_record(stored: crate::storage::StoredUser) -> Result<UserRecord, UserStoreError> {
    let id = stored
        .id
        .parse()
        .map_err(|error: uuid::Error| UserStoreError::InvalidUserId(error.to_string()))?;
    Ok(UserRecord {
        id,
        username_normalized: stored.username_normalized,
        display_name: stored.display_name,
        has_password: stored.has_password,
        is_disabled: stored.is_disabled,
        disabled_reason: stored.disabled_reason,
        disabled_message: stored.disabled_message,
        disabled_at: stored.disabled_at,
        is_admin: stored.is_admin,
        can_manage_server: stored.can_manage_server,
        can_remote_access: stored.can_remote_access,
        can_download: stored.can_download,
        last_login_at: stored.last_login_at,
        last_activity_at: stored.last_activity_at,
    })
}

fn admin_user_list_entry(
    stored: StoredAdminUserListItem,
    preset_source: Option<StoredUserPermissionPresetSource>,
) -> Result<AdminUserListEntry, UserStoreError> {
    let id = stored
        .id
        .parse()
        .map_err(|error: uuid::Error| UserStoreError::InvalidUserId(error.to_string()))?;
    Ok(AdminUserListEntry {
        user: UserRecord {
            id,
            username_normalized: stored.username_normalized,
            display_name: stored.display_name,
            has_password: stored.has_password,
            is_disabled: stored.is_disabled,
            disabled_reason: stored.disabled_reason,
            disabled_message: stored.disabled_message,
            disabled_at: stored.disabled_at,
            is_admin: stored.is_admin,
            can_manage_server: stored.can_manage_server,
            can_remote_access: stored.can_remote_access,
            can_download: stored.can_download,
            last_login_at: stored.last_login_at,
            last_activity_at: stored.last_activity_at,
        },
        email: stored.email,
        email_verified_at: stored.email_verified_at,
        deleted_at: stored.deleted_at,
        deletion_purge_at: stored.deletion_purge_at,
        created_at: stored.created_at,
        current_playback_count: stored.current_playback_count,
        preset_source,
    })
}

fn admin_user_profile(
    stored: crate::storage::StoredUser,
) -> Result<AdminUserProfile, UserStoreError> {
    let email = stored.email.clone();
    let email_verified_at = stored.email_verified_at;
    let deleted_at = stored.deleted_at;
    let deletion_purge_at = stored.deletion_purge_at;
    let user = user_record(stored)?;
    Ok(AdminUserProfile {
        user,
        email,
        email_verified_at,
        deleted_at,
        deletion_purge_at,
    })
}

#[cfg(test)]
mod tests {
    use super::UserStore;
    use crate::{config::Config, storage::Database};

    #[tokio::test]
    async fn changing_a_password_keeps_the_caller_session_and_revokes_the_rest()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let users = UserStore::new(database.clone())?;
        let user = users
            .create_user("viewer", "Viewer", "old password", false)
            .await?;
        let user_id = user.id.to_string();
        for (id, token_hash) in [
            ("session-kept", b"kept".as_slice()),
            ("session-other", b"other".as_slice()),
        ] {
            sqlx::query(
                "INSERT INTO web_sessions (
                     id, user_id, session_token_hash, csrf_token_hash, expires_at
                 ) VALUES (?, ?, ?, ?, unixepoch() + 3600)",
            )
            .bind(id)
            .bind(&user_id)
            .bind(token_hash)
            .bind(b"csrf".as_slice())
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO access_tokens (
                 id, token_hash, user_id, device_id, client_name,
                 device_name, client_version, device_type
             ) VALUES ('token-1', ?, ?, 'device', 'client', 'name', '1', 'DEVICE')",
        )
        .bind(b"token-hash".as_slice())
        .bind(&user_id)
        .execute(database.pool())
        .await?;

        assert!(
            users
                .change_password(
                    &user.id,
                    "old password",
                    "new password",
                    Some(b"kept"),
                    None
                )
                .await?
        );

        let kept: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = 'session-kept'")
                .fetch_one(database.pool())
                .await?;
        let other: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = 'session-other'")
                .fetch_one(database.pool())
                .await?;
        let token: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM access_tokens WHERE id = 'token-1'")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(kept, None, "the caller's session must stay usable");
        assert!(other.is_some(), "other web sessions must be revoked");
        assert!(token.is_some(), "Emby tokens must be revoked");
        Ok(())
    }

    #[tokio::test]
    async fn administrative_password_reset_revokes_every_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let users = UserStore::new(database.clone())?;
        let user = users
            .create_user("viewer", "Viewer", "old password", false)
            .await?;
        let user_id = user.id.to_string();
        sqlx::query(
            "INSERT INTO web_sessions (
                 id, user_id, session_token_hash, csrf_token_hash, expires_at
             ) VALUES ('session-1', ?, ?, ?, unixepoch() + 3600)",
        )
        .bind(&user_id)
        .bind(b"token".as_slice())
        .bind(b"csrf".as_slice())
        .execute(database.pool())
        .await?;

        users
            .update_user(
                &user_id,
                super::UserUpdate {
                    password: Some("reset password"),
                    ..super::UserUpdate::default()
                },
            )
            .await?;

        let revoked: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = 'session-1'")
                .fetch_one(database.pool())
                .await?;
        assert!(revoked.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn list_users_paginated_filters_and_pages_records()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let users = UserStore::new(database.clone())?;
        users
            .create_user("alice", "Alice A", "password-1", true)
            .await?;
        users
            .create_user("alicia", "Alicia B", "password-2", false)
            .await?;
        users
            .create_user("bob", "Bob C", "password-3", false)
            .await?;

        let (matched, total) = users.list_users_paginated(Some("ali"), 0, 10).await?;
        assert_eq!(total, 2);
        assert_eq!(matched.len(), 2);

        let (page, all_total) = users.list_users_paginated(None, 1, 1).await?;
        assert_eq!(all_total, 3);
        assert_eq!(page.len(), 1);
        database.close().await;
        Ok(())
    }
}
