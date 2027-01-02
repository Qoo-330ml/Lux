//! Lux host user provisioning, access control, live playback sessions, and local asset bridge
//! for embedded Hexgate (ADR-056 Phase 4).
//!
//! Replaces all external `EmbyHttpClient` calls across `EmbyMonitorService` and
//! `emby_segments` routes when Hexgate runs embedded inside Lux.

use std::{
    collections::HashMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use hexgate_core::{
    HexError, HostActivePlaybackSession, HostClearDisabledOutcome, HostImagePayload,
    HostLibrarySummary, HostPlaybackSessionQuery, HostPlaybackSessionRecord,
    HostProvisionUserRequest, HostUserAccessLimits, HostUserLibraryScope,
    HostUserProvisioningBridge, HostUserSummary, Result as HexResult,
};

use crate::{
    application::{hexgate::EmbeddedHexgateHandle, user_avatars::UserAvatarService},
    auth::users::{UserRecord, UserStore, UserStoreError, UserUpdate},
    domain::ids::UserId,
    storage::{
        ClearUserDisabledOutcome, Database, PLAYBACK_SESSION_STALE_AFTER_SECONDS,
        StoredHexgatePlaybackSessionQuery, StoredHexgatePlaybackSessionRow, UserPlaybackPolicy,
    },
};

const MAX_POSTER_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Broadcasts an SSE update on Hexgate's `emby` topic after Lux changes a user's disabled state.
///
/// Lux `users` is the single source of truth for `is_disabled` / `disabled_reason` /
/// `disabled_message`, so embedded Hexgate no longer mirrors disabled/ban state in `hex.db`.
pub(crate) async fn sync_lux_user_disabled_state_to_hexgate(
    hexgate: &EmbeddedHexgateHandle,
    user_id: &str,
    _username: &str,
    is_disabled: bool,
) {
    hexgate.state().emit_topic_event(
        "emby",
        serde_json::json!({ "user_id": user_id, "disabled": is_disabled }),
    );
}

/// Marks a soft-deleted Lux user disabled in Hexgate's `emby_user_accounts` shadow table and
/// notifies Hexgate SSE subscribers so stale `enabled = 1` rows do not linger while the user is
/// in Lux's recycle bin.
pub(crate) async fn sync_lux_user_soft_deleted_to_hexgate(
    hexgate: Option<&EmbeddedHexgateHandle>,
    user_id: &str,
) {
    let Some(hexgate) = hexgate else {
        return;
    };
    let trimmed = user_id.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Err(error) = hexgate
        .state()
        .store
        .set_emby_user_account_enabled(trimmed, false)
        .await
    {
        tracing::warn!(
            %error,
            user_id = %trimmed,
            "failed to disable Hexgate emby_user_accounts row after Lux soft-delete"
        );
    }
    hexgate.state().emit_topic_event(
        "emby",
        serde_json::json!({ "user_id": trimmed, "disabled": true, "deleted": true }),
    );
}

/// Re-syncs Hexgate's `emby_user_accounts.enabled` flag after a soft-deleted Lux user is restored.
pub(crate) async fn sync_lux_user_restored_to_hexgate(
    hexgate: Option<&EmbeddedHexgateHandle>,
    user_id: &str,
    is_disabled: bool,
) {
    let Some(hexgate) = hexgate else {
        return;
    };
    let trimmed = user_id.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Err(error) = hexgate
        .state()
        .store
        .set_emby_user_account_enabled(trimmed, !is_disabled)
        .await
    {
        tracing::warn!(
            %error,
            user_id = %trimmed,
            is_disabled,
            "failed to restore Hexgate emby_user_accounts enabled flag after Lux restore"
        );
    }
    hexgate.state().emit_topic_event(
        "emby",
        serde_json::json!({ "user_id": trimmed, "disabled": is_disabled, "restored": true }),
    );
}

/// Permanently removes Hexgate shadow/extension rows (`emby_user_accounts`,
/// `emby_user_group_members`, per-user request policies, and `media_request_votes`) after Lux
/// permanently purges a deleted user.
pub(crate) async fn purge_lux_user_in_hexgate(
    hexgate: Option<&EmbeddedHexgateHandle>,
    user_id: &str,
) {
    let Some(hexgate) = hexgate else {
        return;
    };
    let trimmed = user_id.trim();
    if trimmed.is_empty() {
        return;
    }
    match hexgate.state().store.purge_deleted_host_user(trimmed).await {
        Ok(outcome) => {
            if outcome.accounts_deleted > 0
                || outcome.group_memberships_deleted > 0
                || outcome.request_policies_deleted > 0
                || outcome.request_votes_deleted > 0
            {
                tracing::info!(
                    user_id = %trimmed,
                    accounts_deleted = outcome.accounts_deleted,
                    group_memberships_deleted = outcome.group_memberships_deleted,
                    request_policies_deleted = outcome.request_policies_deleted,
                    request_votes_deleted = outcome.request_votes_deleted,
                    requests_cancelled = outcome.requests_cancelled,
                    "purged Hexgate user shadow records after permanent Lux user deletion"
                );
            }
            hexgate.state().emit_topic_event(
                "emby",
                serde_json::json!({ "user_id": trimmed, "purged": true }),
            );
        }
        Err(error) => {
            tracing::warn!(
                %error,
                user_id = %trimmed,
                "failed to purge Hexgate user shadow records after permanent Lux user deletion"
            );
        }
    }
}

/// One-time startup migration for existing embedded deployments: backfills any active rows from
/// Hexgate's legacy `emby_user_ban_states` table into Lux `users` (`disabled_reason` /
/// `disabled_message`) and then drops `emby_user_ban_states` from `hex.db`.
pub(crate) async fn migrate_legacy_hexgate_ban_states_to_lux(
    hexgate: &EmbeddedHexgateHandle,
    users: &UserStore,
) {
    let pool = hexgate.state().store.pool();
    let table_exists: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'emby_user_ban_states' LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if table_exists.is_none() {
        return;
    }

    let active_rows: Vec<(String, String, String)> = match sqlx::query_as(
        "SELECT emby_user_id, reason, message FROM emby_user_ban_states WHERE active = 1",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                %error,
                "failed to read legacy emby_user_ban_states during Lux single-source migration"
            );
            return;
        }
    };

    let mut migrated = 0_usize;
    for (uid, reason, message) in active_rows {
        let trimmed_uid = uid.trim();
        if trimmed_uid.is_empty() {
            continue;
        }
        let Ok(Some(user)) = users.find_by_id(trimmed_uid).await else {
            continue;
        };
        // Only backfill disabled users whose Lux reason is still empty so we never override
        // an account an administrator has already re-enabled in Lux.
        if !user.is_disabled || !user.disabled_reason.trim().is_empty() {
            continue;
        }
        let reason_trimmed = reason.trim();
        let message_trimmed = message.trim();
        if reason_trimmed.is_empty() && message_trimmed.is_empty() {
            continue;
        }
        match users
            .update_user(
                trimmed_uid,
                UserUpdate {
                    is_disabled: Some(true),
                    disabled_reason: (!reason_trimmed.is_empty()).then_some(reason_trimmed),
                    disabled_message: Some(message_trimmed),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(Some(_)) => migrated += 1,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    user_id = %trimmed_uid,
                    "failed to backfill legacy ban reason into Lux users"
                );
            }
        }
    }

    if let Err(error) = sqlx::query("DROP TABLE IF EXISTS emby_user_ban_states")
        .execute(pool)
        .await
    {
        tracing::warn!(
            %error,
            "failed to drop legacy emby_user_ban_states table after Lux migration"
        );
    } else {
        tracing::info!(
            migrated_reasons = migrated,
            "migrated legacy emby_user_ban_states into Lux users and dropped legacy table"
        );
    }
}

pub(crate) struct LuxUserProvisioningBridge {
    database: Database,
    users: UserStore,
    avatars: UserAvatarService,
}

impl LuxUserProvisioningBridge {
    pub(crate) fn new(database: Database, users: UserStore, avatars: UserAvatarService) -> Self {
        Self {
            database,
            users,
            avatars,
        }
    }

    async fn build_user_summary(&self, user: UserRecord) -> HexResult<HostUserSummary> {
        let user_id = user.id.to_string();
        let mode = self
            .database
            .user_library_access_mode(&user_id)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        let all_libraries_allowed = !matches!(mode.as_deref(), Some("SELECTED"));
        let allowed_library_ids = if all_libraries_allowed {
            Vec::new()
        } else {
            self.database
                .list_selected_library_ids_for_user(&user_id)
                .await
                .map_err(|err| HexError::Database(err.to_string()))?
        };
        let policy = self
            .database
            .get_user_playback_policy(&user_id)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        let max_sessions = policy.and_then(|p| {
            if p.max_simultaneous_playbacks > 0 {
                i32::try_from(p.max_simultaneous_playbacks).ok()
            } else {
                None
            }
        });

        Ok(HostUserSummary {
            id: user_id,
            username: user.username_normalized,
            display_name: user.display_name,
            is_admin: user.is_admin,
            is_disabled: user.is_disabled,
            disabled_reason: user.disabled_reason,
            disabled_message: user.disabled_message,
            disabled_at: user.disabled_at,
            allowed_library_ids,
            all_libraries_allowed,
            max_concurrent_ips: None,
            max_sessions,
        })
    }
}

fn map_user_store_err(err: UserStoreError) -> HexError {
    match err {
        UserStoreError::InvalidUsername
        | UserStoreError::InvalidEmail
        | UserStoreError::InvalidUserId(_)
        | UserStoreError::InvalidPlaybackPolicy
        | UserStoreError::InvalidDisplayPreferences
        | UserStoreError::Password(_)
        | UserStoreError::SetupAlreadyCompleted => HexError::InvalidInput(err.to_string()),
        UserStoreError::LastManager => HexError::Auth(err.to_string()),
        UserStoreError::Storage(storage_err) => HexError::Database(storage_err.to_string()),
    }
}

fn map_library_collection_type(kind: &str) -> String {
    match kind.trim().to_ascii_uppercase().as_str() {
        "MOVIE" | "MOVIES" => "movies".to_owned(),
        "TV" | "SERIES" | "TVSHOWS" => "tvshows".to_owned(),
        "MUSIC" => "music".to_owned(),
        other => other.to_ascii_lowercase(),
    }
}

fn map_item_type_for_emby(item_type: Option<&str>) -> Option<String> {
    match item_type.map(str::trim) {
        Some(raw) if raw.eq_ignore_ascii_case("MOVIE") => Some("Movie".to_owned()),
        Some(raw) if raw.eq_ignore_ascii_case("EPISODE") => Some("Episode".to_owned()),
        Some(raw) if raw.eq_ignore_ascii_case("SERIES") => Some("Series".to_owned()),
        Some(raw) if !raw.is_empty() => Some(raw.to_owned()),
        _ => None,
    }
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && &bytes[8..12] == b"avif" {
        Some("image/avif")
    } else {
        None
    }
}

fn current_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[async_trait]
impl HostUserProvisioningBridge for LuxUserProvisioningBridge {
    async fn list_libraries(&self) -> HexResult<Vec<HostLibrarySummary>> {
        let libraries = self
            .database
            .list_libraries()
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        let roots = self
            .database
            .list_all_enabled_library_roots()
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;

        let mut roots_by_library: HashMap<String, Vec<String>> = HashMap::new();
        for root in roots {
            let path = if root.canonical_path.trim().is_empty() {
                root.display_path
            } else {
                root.canonical_path
            };
            if !path.trim().is_empty() {
                roots_by_library
                    .entry(root.library_id)
                    .or_default()
                    .push(path);
            }
        }

        let mut out = Vec::with_capacity(libraries.len());
        for lib in libraries {
            if !lib.is_enabled {
                continue;
            }
            let root_paths = roots_by_library.remove(&lib.id).unwrap_or_default();
            out.push(HostLibrarySummary {
                id: lib.id,
                name: lib.name,
                collection_type: map_library_collection_type(&lib.kind),
                root_paths,
            });
        }
        Ok(out)
    }

    async fn list_users(&self) -> HexResult<Vec<HostUserSummary>> {
        let users = self.users.list_users().await.map_err(map_user_store_err)?;
        let mut out = Vec::with_capacity(users.len());
        for user in users {
            out.push(self.build_user_summary(user).await?);
        }
        Ok(out)
    }

    async fn get_user(&self, user_id: &str) -> HexResult<Option<HostUserSummary>> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match self.users.find_by_id(trimmed).await {
            Ok(Some(user)) => Ok(Some(self.build_user_summary(user).await?)),
            Ok(None) | Err(UserStoreError::InvalidUserId(_)) => Ok(None),
            Err(err) => Err(map_user_store_err(err)),
        }
    }

    async fn find_user_by_name(&self, username: &str) -> HexResult<Option<HostUserSummary>> {
        let trimmed = username.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match self.users.find_by_username(trimmed).await {
            Ok(Some(user)) => Ok(Some(self.build_user_summary(user).await?)),
            Ok(None) | Err(UserStoreError::InvalidUsername) => Ok(None),
            Err(err) => Err(map_user_store_err(err)),
        }
    }

    async fn create_user(&self, req: HostProvisionUserRequest) -> HexResult<HostUserSummary> {
        let display_name = req
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(req.username.trim());
        let created = self
            .users
            .create_user(
                req.username.trim(),
                display_name,
                &req.password,
                req.is_admin,
            )
            .await
            .map_err(map_user_store_err)?;
        let user_id = created.id.to_string();

        if !req.all_libraries_allowed {
            let applied = self
                .database
                .replace_user_library_access_mode(&user_id, "SELECTED", &req.allowed_library_ids)
                .await;
            if let Err(err) = applied {
                let _ = self.users.delete_user(&user_id).await;
                return Err(HexError::Database(err.to_string()));
            }
        }

        self.build_user_summary(created).await
    }

    async fn rollback_provisioned_user(&self, user_id: &str) -> HexResult<()> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        match self.users.delete_user(trimmed).await {
            Ok(_) | Err(UserStoreError::InvalidUserId(_)) => Ok(()),
            Err(err) => Err(map_user_store_err(err)),
        }
    }

    async fn set_user_enabled(&self, user_id: &str, enabled: bool, reason: &str) -> HexResult<()> {
        let trimmed = reason.trim();
        let (reason_code, message) = if enabled {
            ("", "")
        } else if trimmed.is_empty() {
            ("admin_manual", "disabled by admin")
        } else if trimmed.contains(' ') {
            ("admin_manual", trimmed)
        } else {
            (trimmed, "")
        };
        self.set_user_disabled_state(user_id, !enabled, reason_code, message)
            .await
    }

    async fn set_user_disabled_state(
        &self,
        user_id: &str,
        disabled: bool,
        reason: &str,
        message: &str,
    ) -> HexResult<()> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let reason_trimmed = reason.trim();
        let message_trimmed = message.trim();
        let updated = self
            .users
            .update_user(
                trimmed,
                UserUpdate {
                    is_disabled: Some(disabled),
                    disabled_reason: disabled.then_some(reason_trimmed).filter(|s| !s.is_empty()),
                    disabled_message: disabled.then_some(message_trimmed),
                    ..Default::default()
                },
            )
            .await
            .map_err(map_user_store_err)?;
        if updated.is_none() {
            return Err(HexError::NotFound(format!("lux user {trimmed} not found")));
        }
        if disabled {
            let _ = self
                .database
                .revoke_all_web_sessions_for_user(trimmed, None)
                .await;
            let _ = self
                .database
                .revoke_all_access_tokens_for_user(trimmed)
                .await;
        }
        Ok(())
    }

    async fn set_user_disabled_if_not_other_reason(
        &self,
        user_id: &str,
        reason: &str,
        message: &str,
    ) -> HexResult<bool> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let applied = self
            .users
            .set_user_disabled_if_not_other_reason(trimmed, reason, message)
            .await
            .map_err(map_user_store_err)?;
        if applied {
            let _ = self
                .database
                .revoke_all_web_sessions_for_user(trimmed, None)
                .await;
            let _ = self
                .database
                .revoke_all_access_tokens_for_user(trimmed)
                .await;
        }
        Ok(applied)
    }

    async fn clear_user_disabled_if_reason(
        &self,
        user_id: &str,
        expected_reason: &str,
    ) -> HexResult<HostClearDisabledOutcome> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        match self
            .users
            .clear_user_disabled_if_reason(trimmed, expected_reason)
            .await
            .map_err(map_user_store_err)?
        {
            ClearUserDisabledOutcome::Cleared => Ok(HostClearDisabledOutcome::Cleared),
            ClearUserDisabledOutcome::NotDisabled => Ok(HostClearDisabledOutcome::NotDisabled),
            ClearUserDisabledOutcome::DifferentReason(other) => {
                Ok(HostClearDisabledOutcome::DifferentReason(other))
            }
            ClearUserDisabledOutcome::NotFound => Ok(HostClearDisabledOutcome::NotFound),
        }
    }

    async fn list_disabled_users(
        &self,
        reason_filter: Option<&str>,
    ) -> HexResult<Vec<HostUserSummary>> {
        let users = self
            .users
            .list_disabled_users(reason_filter)
            .await
            .map_err(map_user_store_err)?;
        let mut out = Vec::with_capacity(users.len());
        for user in users {
            out.push(self.build_user_summary(user).await?);
        }
        Ok(out)
    }

    async fn update_user_library_scope(
        &self,
        user_id: &str,
        scope: HostUserLibraryScope,
    ) -> HexResult<()> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let mode = if scope.all_libraries_allowed {
            "ALL"
        } else {
            "SELECTED"
        };
        let ids: &[String] = if scope.all_libraries_allowed {
            &[]
        } else {
            &scope.allowed_library_ids
        };
        let updated = self
            .database
            .replace_user_library_access_mode(trimmed, mode, ids)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        if !updated {
            return Err(HexError::NotFound(format!("lux user {trimmed} not found")));
        }
        Ok(())
    }

    async fn update_user_access_limits(
        &self,
        user_id: &str,
        limits: HostUserAccessLimits,
    ) -> HexResult<()> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let Some(mut policy) = self
            .database
            .get_user_playback_policy(trimmed)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?
        else {
            return Err(HexError::NotFound(format!("lux user {trimmed} not found")));
        };
        if let Some(max_sessions) = limits.max_sessions {
            policy = UserPlaybackPolicy {
                max_simultaneous_playbacks: i64::from(max_sessions.max(0)),
                ..policy
            };
        }
        let updated = self
            .database
            .update_user_playback_policy(trimmed, policy)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        if !updated {
            return Err(HexError::NotFound(format!("lux user {trimmed} not found")));
        }
        Ok(())
    }

    async fn list_active_playback_sessions(&self) -> HexResult<Vec<HostActivePlaybackSession>> {
        let rows = self
            .database
            .list_active_playback_sessions_for_hexgate(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|row| HostActivePlaybackSession {
                session_id: row.session_id,
                user_id: row.user_id,
                user_name: row.user_name,
                client_name: row.client_name,
                device_id: row.device_id,
                device_name: row.device_name,
                remote_ip: row.remote_ip,
                item_id: (!row.item_id.trim().is_empty()).then_some(row.item_id),
                item_name: row.item_name,
                item_type: map_item_type_for_emby(row.item_type.as_deref()),
                series_name: row.series_name,
                season_number: row.season_number.and_then(|n| i32::try_from(n).ok()),
                episode_number: row.episode_number.and_then(|n| i32::try_from(n).ok()),
                position_ticks: Some(row.position_ticks),
                duration_ticks: row.duration_ticks,
                is_paused: row.is_paused != 0,
                play_method: Some("DirectPlay".to_owned()),
                last_activity_epoch_ms: row.last_event_at.saturating_mul(1000),
            })
            .collect())
    }

    async fn query_playback_sessions(
        &self,
        query: &HostPlaybackSessionQuery,
    ) -> HexResult<Option<(Vec<HostPlaybackSessionRecord>, i64)>> {
        let storage_query = StoredHexgatePlaybackSessionQuery {
            user: query.user.as_deref(),
            media: query.media.as_deref(),
            client: query.client.as_deref(),
            ip: query.ip.as_deref(),
            from_unix: query.from_unix,
            to_unix: query.to_unix,
            active_only: query.active_only,
            page: query.page.max(1),
            page_size: query.page_size.clamp(1, 500),
        };
        let (rows, total) = self
            .database
            .query_playback_sessions_for_hexgate(
                &storage_query,
                PLAYBACK_SESSION_STALE_AFTER_SECONDS,
            )
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        let now = current_unix_seconds();
        let active_cutoff = now.saturating_sub(PLAYBACK_SESSION_STALE_AFTER_SECONDS);
        let mapped = rows
            .into_iter()
            .map(|row| map_playback_session_row_for_hexgate(row, active_cutoff))
            .collect();
        Ok(Some((mapped, total)))
    }

    async fn stop_playback_session(&self, session_id: &str, _reason: &str) -> HexResult<bool> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        self.database
            .stop_playback_session(trimmed, current_unix_seconds())
            .await
            .map_err(|err| HexError::Database(err.to_string()))
    }

    async fn get_user_avatar(&self, user_id: &str) -> HexResult<Option<HostImagePayload>> {
        let Ok(parsed_id) = user_id.trim().parse::<UserId>() else {
            return Ok(None);
        };
        match self.avatars.load(parsed_id).await {
            Ok(Some(avatar)) => Ok(Some(HostImagePayload {
                content_type: avatar.content_type.to_owned(),
                bytes: avatar.bytes,
            })),
            Ok(None) => Ok(None),
            Err(err) => {
                tracing::debug!(error = %err, user_id = %user_id, "failed to load Lux user avatar");
                Ok(None)
            }
        }
    }

    async fn get_item_poster(&self, item_id: &str) -> HexResult<Option<HostImagePayload>> {
        let trimmed = item_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let candidates = self
            .database
            .list_item_image_candidates(trimmed, "POSTER", 0)
            .await
            .map_err(|err| HexError::Database(err.to_string()))?;
        for candidate in candidates {
            let root = Path::new(&candidate.root_path);
            let Ok(canonical_root) = tokio::fs::canonicalize(root).await else {
                continue;
            };
            let local = Path::new(&candidate.local_path);
            let joined = if local.is_absolute() {
                local.to_path_buf()
            } else {
                canonical_root.join(local)
            };
            let Ok(canonical_file) = tokio::fs::canonicalize(&joined).await else {
                continue;
            };
            if !canonical_file.starts_with(&canonical_root) {
                continue;
            }
            let Ok(meta) = tokio::fs::metadata(&canonical_file).await else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_POSTER_IMAGE_BYTES {
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&canonical_file).await else {
                continue;
            };
            let content_type = detect_image_mime(&bytes).unwrap_or("image/jpeg").to_owned();
            return Ok(Some(HostImagePayload {
                content_type,
                bytes,
            }));
        }
        Ok(None)
    }
}

fn format_media_label(row: &StoredHexgatePlaybackSessionRow) -> String {
    let item_title = row.item_name.as_deref().unwrap_or("").trim();
    let series_name = row.series_name.as_deref().unwrap_or("").trim();
    if !series_name.is_empty() {
        if let (Some(season), Some(episode)) = (row.season_number, row.episode_number) {
            if !item_title.is_empty() {
                return format!("{series_name} S{season:02}E{episode:02} {item_title}");
            }
            return format!("{series_name} S{season:02}E{episode:02}");
        }
        if !item_title.is_empty() && item_title != series_name {
            return format!("{series_name} - {item_title}");
        }
        return series_name.to_owned();
    }
    if !item_title.is_empty() {
        item_title.to_owned()
    } else {
        row.item_id.clone()
    }
}

fn map_playback_session_row_for_hexgate(
    row: StoredHexgatePlaybackSessionRow,
    active_cutoff: i64,
) -> HostPlaybackSessionRecord {
    let media = format_media_label(&row);
    let is_active = row.state != "STOPPED" && row.last_event_at > active_cutoff;
    let ended_at_unix = if is_active {
        None
    } else {
        Some(row.last_event_at.max(row.started_at))
    };
    let duration_seconds = row.last_event_at.saturating_sub(row.started_at).max(0);
    let progress_percent = match row.duration_ticks {
        Some(dur) if dur > 0 => {
            let pct = (row.position_ticks.max(0) as f64 / dur as f64) * 100.0;
            (pct.clamp(0.0, 100.0) * 100.0).round() / 100.0
        }
        _ => 0.0,
    };
    let source = match row.source_kind.as_str() {
        "STRM_URL" => "strm".to_owned(),
        "LOCAL_FILE" => "local".to_owned(),
        other => other.to_ascii_lowercase(),
    };
    HostPlaybackSessionRecord {
        session_id: row.session_id,
        user_id: row.user_id,
        user_name: row.user_name,
        item_id: row.item_id,
        media,
        source,
        driver: String::new(),
        ip: row.remote_ip,
        client: row.client_name,
        device: row.device_name,
        started_at_unix: row.started_at,
        ended_at_unix,
        duration_seconds,
        progress_percent,
        updated_at_unix: row.last_event_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::users::UserUpdate;
    use crate::storage::test_database;
    use std::sync::Arc;

    #[tokio::test]
    async fn lux_user_provisioning_bridge_manages_users_libraries_and_sessions() {
        let (tmp, db) = test_database().await.expect("test db");
        let users = UserStore::new(db.clone()).expect("user store");
        let avatars = UserAvatarService::new(tmp.path().join("avatars"));
        let bridge = LuxUserProvisioningBridge::new(db.clone(), users.clone(), avatars);

        // Seed a library + root + media item
        let lib_id = uuid::Uuid::now_v7().to_string();
        let root_id = uuid::Uuid::now_v7().to_string();
        let item_id = uuid::Uuid::now_v7().to_string();
        sqlx::query("INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, '4K Movies', 'MOVIE', 1)")
            .bind(&lib_id)
            .execute(db.pool())
            .await
            .expect("insert library");
        sqlx::query("INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable) VALUES (?, ?, '/media/movies', '/media/movies', 1, 1)")
            .bind(&root_id)
            .bind(&lib_id)
            .execute(db.pool())
            .await
            .expect("insert root");
        sqlx::query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status) VALUES (?, ?, 'MOVIE', 'Inception', 'inception', 'LOCAL_CONFIRMED')")
            .bind(&item_id)
            .bind(&lib_id)
            .execute(db.pool())
            .await
            .expect("insert item");

        // Create an admin first so disabling/rolling back a member never hits LastManager
        let _admin = users
            .create_user("rootadmin", "Root Admin", "StrongPass123!", true)
            .await
            .expect("seed admin");

        let libs = bridge.list_libraries().await.expect("list libraries");
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0].id, lib_id);
        assert_eq!(libs[0].collection_type, "movies");
        assert_eq!(libs[0].root_paths, vec!["/media/movies".to_owned()]);

        // Create member user scoped to selected library
        let created = bridge
            .create_user(HostProvisionUserRequest {
                username: "hexmember".into(),
                password: "StrongPassword123!".into(),
                display_name: Some("Hex Member".into()),
                is_admin: false,
                all_libraries_allowed: false,
                allowed_library_ids: vec![lib_id.clone()],
            })
            .await
            .expect("create user");
        assert_eq!(created.username, "hexmember");
        assert!(!created.all_libraries_allowed);
        assert_eq!(created.allowed_library_ids, vec![lib_id.clone()]);

        // Find by name + update scope to ALL + update limits
        let found = bridge
            .find_user_by_name("hexmember")
            .await
            .expect("find by name")
            .expect("must exist");
        assert_eq!(found.id, created.id);

        bridge
            .update_user_library_scope(
                &created.id,
                HostUserLibraryScope {
                    all_libraries_allowed: true,
                    allowed_library_ids: vec![],
                },
            )
            .await
            .expect("update scope");
        bridge
            .update_user_access_limits(
                &created.id,
                HostUserAccessLimits {
                    max_concurrent_ips: None,
                    max_sessions: Some(3),
                },
            )
            .await
            .expect("update limits");
        let refreshed = bridge
            .get_user(&created.id)
            .await
            .expect("get user")
            .expect("must exist");
        assert!(refreshed.all_libraries_allowed);
        assert_eq!(refreshed.max_sessions, Some(3));

        // Seed an active playback session and verify list + stop
        let session_id = uuid::Uuid::now_v7().to_string();
        let now = current_unix_seconds();
        sqlx::query(
            "INSERT INTO playback_sessions
                (id, user_id, item_id, media_source_id, play_session_id, device_id, client, device_name, client_version, device_type, remote_ip, state, position_ticks, duration_ticks, is_paused, started_at, last_event_at)
             VALUES (?, ?, ?, NULL, 'ps-1', 'dev-1', 'Infuse', 'Apple TV', '8.0', 'tvOS', '198.51.100.20', 'PLAYING', 10000000, 72000000000, 0, ?, ?)",
        )
        .bind(&session_id)
        .bind(&created.id)
        .bind(&item_id)
        .bind(now)
        .bind(now)
        .execute(db.pool())
        .await
        .expect("insert active session");

        let sessions = bridge
            .list_active_playback_sessions()
            .await
            .expect("list sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, session_id);
        assert_eq!(sessions[0].user_id, created.id);
        assert_eq!(sessions[0].item_name.as_deref(), Some("Inception"));
        assert_eq!(sessions[0].item_type.as_deref(), Some("Movie"));

        assert!(
            bridge
                .stop_playback_session(&session_id, "risk kick")
                .await
                .expect("stop session")
        );
        let sessions_after = bridge
            .list_active_playback_sessions()
            .await
            .expect("list sessions after stop");
        assert!(sessions_after.is_empty());

        // Disable then rollback user
        bridge
            .set_user_enabled(&created.id, false, "expired")
            .await
            .expect("disable user");
        let disabled = bridge
            .get_user(&created.id)
            .await
            .expect("get disabled")
            .expect("exists");
        assert!(disabled.is_disabled);

        bridge
            .rollback_provisioned_user(&created.id)
            .await
            .expect("rollback user");
        assert!(
            bridge
                .get_user(&created.id)
                .await
                .expect("get after rollback")
                .is_none()
        );
    }

    #[tokio::test]
    async fn embedded_hexgate_omits_legacy_ban_states_table_and_uses_lux_ssot() {
        let (tmp, db) = test_database().await.expect("test db");
        let users = UserStore::new(db.clone()).expect("user store");
        let avatars = UserAvatarService::new(tmp.path().join("avatars"));
        let bridge = Arc::new(LuxUserProvisioningBridge::new(
            db.clone(),
            users.clone(),
            avatars,
        ));

        let _admin = users
            .create_user("rootadmin", "Root Admin", "StrongPass123!", true)
            .await
            .expect("seed admin");
        let member = users
            .create_user("viewer", "Viewer", "StrongPass123!", false)
            .await
            .expect("seed member");
        let member_id = member.id.to_string();

        let hexgate =
            EmbeddedHexgateHandle::prepare(crate::application::hexgate::EmbeddedHexgateConfig {
                config_path: tmp.path().join("config.yaml"),
                db_path: tmp.path().join("hex.db"),
                playback_listen_addr: None,
            })
            .await
            .expect("prepare embedded hexgate");
        hexgate.state().set_host_users(Some(bridge.clone()));

        // Embedded hex.db must NOT create the legacy emby_user_ban_states table.
        let legacy_table_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'emby_user_ban_states'",
        )
        .fetch_one(hexgate.state().db.pool())
        .await
        .expect("check sqlite_master");
        assert_eq!(legacy_table_count, 0);

        // 1. Disable via bridge with risk reason -> stored directly on Lux users.
        bridge
            .set_user_disabled_state(&member_id, true, "risk:multi_ip", "同时在 3 个 IP 播放")
            .await
            .expect("disable via bridge");
        let summary = bridge
            .get_user(&member_id)
            .await
            .expect("get user")
            .expect("member exists");
        assert!(summary.is_disabled);
        assert_eq!(summary.disabled_reason, "risk:multi_ip");
        assert_eq!(summary.disabled_message, "同时在 3 个 IP 播放");
        assert!(summary.disabled_at.is_some());

        // 2. Grace auto-ban must NEVER overwrite an active non-grace ban.
        let overwritten = bridge
            .set_user_disabled_if_not_other_reason(
                &member_id,
                "expired_grace_exhausted",
                "grace exhausted",
            )
            .await
            .expect("conditional disable");
        assert!(!overwritten);

        // 3. Conditional clear with wrong reason leaves user disabled and returns DifferentReason.
        let clear_wrong = bridge
            .clear_user_disabled_if_reason(&member_id, "expired_grace_exhausted")
            .await
            .expect("clear wrong reason");
        assert_eq!(
            clear_wrong,
            HostClearDisabledOutcome::DifferentReason("risk:multi_ip".to_owned())
        );

        // 4. list_disabled_users filters accurately by reason.
        let risk_users = bridge
            .list_disabled_users(Some("risk:multi_ip"))
            .await
            .expect("list risk disabled");
        assert_eq!(risk_users.len(), 1);
        assert_eq!(risk_users[0].id, member_id);
        let grace_users = bridge
            .list_disabled_users(Some("expired_grace_exhausted"))
            .await
            .expect("list grace disabled");
        assert!(grace_users.is_empty());

        // 5. Playback access check reads disabled reason directly from Lux users (no legacy table).
        let access_status =
            hexgate_server::auth::check_emby_user_playback_access(hexgate.state(), &member_id)
                .await;
        assert!(matches!(
            access_status,
            hexgate_server::auth::EmbyUserAccessStatus::Banned { .. }
        ));

        // 6. EmbyMonitorService::set_user_disabled re-enables directly on Lux users.
        hexgate
            .state()
            .services
            .monitor
            .set_user_disabled(&member_id, false)
            .await
            .expect("re-enable via emby monitor");
        let after_enable = bridge
            .get_user(&member_id)
            .await
            .expect("get user after enable")
            .expect("member exists");
        assert!(!after_enable.is_disabled);
        assert!(after_enable.disabled_reason.is_empty());
        assert!(after_enable.disabled_message.is_empty());
        assert!(after_enable.disabled_at.is_none());

        // 7. Conditional disable succeeds once enabled, and conditional clear with matching reason clears it.
        let grace_set = bridge
            .set_user_disabled_if_not_other_reason(
                &member_id,
                "expired_grace_exhausted",
                "宽限耗尽",
            )
            .await
            .expect("set grace ban");
        assert!(grace_set);
        let cleared = bridge
            .clear_user_disabled_if_reason(&member_id, "expired_grace_exhausted")
            .await
            .expect("clear grace ban");
        assert_eq!(cleared, HostClearDisabledOutcome::Cleared);

        hexgate.shutdown().await;
    }

    #[tokio::test]
    async fn migrate_legacy_hexgate_ban_states_to_lux_backfills_reasons_and_drops_table() {
        let (tmp, db) = test_database().await.expect("test db");
        let users = UserStore::new(db.clone()).expect("user store");

        let _admin = users
            .create_user("rootadmin", "Root Admin", "StrongPass123!", true)
            .await
            .expect("seed admin");
        let disabled_empty = users
            .create_user("viewer_a", "Viewer A", "StrongPass123!", false)
            .await
            .expect("seed viewer_a");
        let enabled_user = users
            .create_user("viewer_b", "Viewer B", "StrongPass123!", false)
            .await
            .expect("seed viewer_b");
        let disabled_manual = users
            .create_user("viewer_c", "Viewer C", "StrongPass123!", false)
            .await
            .expect("seed viewer_c");

        // Simulate pre-migration state: viewer_a was disabled before migration 0267 (empty reason),
        // viewer_c is disabled in Lux with an explicit admin_manual reason, viewer_b is enabled.
        sqlx::query(
            "UPDATE users SET is_disabled = 1, disabled_reason = '', disabled_message = '' WHERE id = ?",
        )
        .bind(disabled_empty.id.to_string())
        .execute(db.pool())
        .await
        .expect("simulate pre-migration disabled viewer_a");
        users
            .update_user(
                &disabled_manual.id.to_string(),
                UserUpdate {
                    is_disabled: Some(true),
                    disabled_reason: Some("admin_manual"),
                    disabled_message: Some("管理员手动禁用"),
                    ..Default::default()
                },
            )
            .await
            .expect("disable viewer_c with admin_manual");

        let hexgate =
            EmbeddedHexgateHandle::prepare(crate::application::hexgate::EmbeddedHexgateConfig {
                config_path: tmp.path().join("config.yaml"),
                db_path: tmp.path().join("hex.db"),
                playback_listen_addr: None,
            })
            .await
            .expect("prepare embedded hexgate");

        // Manually recreate the legacy emby_user_ban_states table as if upgrading an older hex.db.
        let pool = hexgate.state().db.pool();
        sqlx::query(
            "CREATE TABLE emby_user_ban_states (emby_user_id TEXT PRIMARY KEY, emby_user_name TEXT NOT NULL DEFAULT '', reason TEXT NOT NULL DEFAULT '', active INTEGER NOT NULL DEFAULT 0, message TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '', cleared_at TEXT)",
        )
        .execute(pool)
        .await
        .expect("create legacy ban table");
        let now = "2026-01-01T00:00:00Z";
        for (uid, uname, reason, msg) in [
            (
                disabled_empty.id.to_string(),
                "viewer_a",
                "risk:multi_ip",
                "3 IPs active",
            ),
            (
                enabled_user.id.to_string(),
                "viewer_b",
                "expired_grace_exhausted",
                "grace expired",
            ),
            (
                disabled_manual.id.to_string(),
                "viewer_c",
                "expired_grace_exhausted",
                "stale grace",
            ),
        ] {
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, ?, ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uname)
            .bind(reason)
            .bind(msg)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await
            .expect("insert legacy ban row");
        }

        migrate_legacy_hexgate_ban_states_to_lux(&hexgate, &users).await;

        // Legacy table must be dropped after migration.
        let remaining_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'emby_user_ban_states'",
        )
        .fetch_one(pool)
        .await
        .expect("check table dropped");
        assert_eq!(remaining_tables, 0);

        // viewer_a backfilled from legacy ban table.
        let a_after = users
            .find_by_id(&disabled_empty.id.to_string())
            .await
            .expect("load viewer_a")
            .expect("viewer_a exists");
        assert!(a_after.is_disabled);
        assert_eq!(a_after.disabled_reason, "risk:multi_ip");
        assert_eq!(a_after.disabled_message, "3 IPs active");

        // viewer_b stays enabled (Lux is_disabled is authoritative).
        let b_after = users
            .find_by_id(&enabled_user.id.to_string())
            .await
            .expect("load viewer_b")
            .expect("viewer_b exists");
        assert!(!b_after.is_disabled);
        assert!(b_after.disabled_reason.is_empty());

        // viewer_c keeps its existing Lux admin_manual reason.
        let c_after = users
            .find_by_id(&disabled_manual.id.to_string())
            .await
            .expect("load viewer_c")
            .expect("viewer_c exists");
        assert!(c_after.is_disabled);
        assert_eq!(c_after.disabled_reason, "admin_manual");
        assert_eq!(c_after.disabled_message, "管理员手动禁用");

        hexgate.shutdown().await;
    }

    #[tokio::test]
    async fn query_playback_sessions_reads_lux_ssot_with_filters_and_pagination() {
        let (tmp, db) = test_database().await.expect("test db");
        let users = UserStore::new(db.clone()).expect("user store");
        let avatars = UserAvatarService::new(tmp.path().join("avatars"));
        let bridge = LuxUserProvisioningBridge::new(db.clone(), users.clone(), avatars);

        let alice = users
            .create_user("alice", "Alice", "StrongPass123!", true)
            .await
            .expect("alice");
        let bob = users
            .create_user("bob", "Bob", "StrongPass123!", false)
            .await
            .expect("bob");

        let lib_id = uuid::Uuid::now_v7().to_string();
        let movie_id = uuid::Uuid::now_v7().to_string();
        let series_id = uuid::Uuid::now_v7().to_string();
        let episode_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Movies', 'MOVIE', 1)",
        )
        .bind(&lib_id)
        .execute(db.pool())
        .await
        .expect("library");
        sqlx::query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status) VALUES (?, ?, 'MOVIE', 'Dune', 'dune', 'LOCAL_CONFIRMED')")
            .bind(&movie_id)
            .bind(&lib_id)
            .execute(db.pool())
            .await
            .expect("movie");
        sqlx::query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status) VALUES (?, ?, 'SERIES', 'Severance', 'severance', 'LOCAL_CONFIRMED')")
            .bind(&series_id)
            .bind(&lib_id)
            .execute(db.pool())
            .await
            .expect("series");
        sqlx::query("INSERT INTO media_items (id, library_id, item_type, series_id, season_number, episode_number, title, sort_title, identification_status) VALUES (?, ?, 'EPISODE', ?, 1, 2, 'Half Loop', 'half loop', 'LOCAL_CONFIRMED')")
            .bind(&episode_id)
            .bind(&lib_id)
            .bind(&series_id)
            .execute(db.pool())
            .await
            .expect("episode");

        let now = current_unix_seconds();
        // Session 1: Alice, stopped movie 1 hour ago
        sqlx::query(
            "INSERT INTO playback_sessions (id, user_id, item_id, media_source_id, play_session_id, device_id, client, device_name, remote_ip, state, position_ticks, duration_ticks, is_paused, started_at, last_event_at)
             VALUES ('s1', ?, ?, NULL, 'ps1', 'dev-1', 'Infuse', 'Apple TV', '10.0.0.5', 'STOPPED', 500, 1000, 0, ?, ?)",
        )
        .bind(alice.id.to_string())
        .bind(&movie_id)
        .bind(now - 3600)
        .bind(now - 3000)
        .execute(db.pool())
        .await
        .expect("insert s1");

        // Session 2: Bob, active episode now
        sqlx::query(
            "INSERT INTO playback_sessions (id, user_id, item_id, media_source_id, play_session_id, device_id, client, device_name, remote_ip, state, position_ticks, duration_ticks, is_paused, started_at, last_event_at)
             VALUES ('s2', ?, ?, NULL, 'ps2', 'dev-2', 'VidHub', 'iPad Pro', '10.0.0.9', 'PLAYING', 250, 1000, 0, ?, ?)",
        )
        .bind(bob.id.to_string())
        .bind(&episode_id)
        .bind(now - 60)
        .bind(now)
        .execute(db.pool())
        .await
        .expect("insert s2");

        // Unfiltered query returns both, newest first.
        let (all, total) = bridge
            .query_playback_sessions(&HostPlaybackSessionQuery {
                page: 1,
                page_size: 20,
                ..Default::default()
            })
            .await
            .expect("query all")
            .expect("host returned Some");
        assert_eq!(total, 2);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].session_id, "s2");
        assert_eq!(all[0].media, "Severance S01E02 Half Loop");
        assert!(all[0].ended_at_unix.is_none());
        assert_eq!(all[0].progress_percent, 25.0);
        assert_eq!(all[1].session_id, "s1");
        assert_eq!(all[1].media, "Dune");
        assert_eq!(all[1].ended_at_unix, Some(now - 3000));
        assert_eq!(all[1].duration_seconds, 600);
        assert_eq!(all[1].progress_percent, 50.0);

        // Active-only filter returns only Bob's live session.
        let (active, active_total) = bridge
            .query_playback_sessions(&HostPlaybackSessionQuery {
                active_only: true,
                page: 1,
                page_size: 20,
                ..Default::default()
            })
            .await
            .expect("query active")
            .expect("host returned Some");
        assert_eq!(active_total, 1);
        assert_eq!(active[0].session_id, "s2");

        // User + client + media filter matches Alice's Dune session.
        let (filtered, filtered_total) = bridge
            .query_playback_sessions(&HostPlaybackSessionQuery {
                user: Some("alice".into()),
                media: Some("dune".into()),
                client: Some("infuse".into()),
                ip: Some("10.0.0.5".into()),
                page: 1,
                page_size: 20,
                ..Default::default()
            })
            .await
            .expect("query filtered")
            .expect("host returned Some");
        assert_eq!(filtered_total, 1);
        assert_eq!(filtered[0].session_id, "s1");
    }
}
