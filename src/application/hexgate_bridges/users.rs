//! Lux host user provisioning, access control, live playback sessions, and local asset bridge
//! for embedded Hexgate (ADR-056 Phase 4).
//!
//! Replaces all external `EmbyHttpClient` calls across `EmbyMonitorService`, `EconomyService`,
//! `PaymentService`, and `emby_segments` routes when Hexgate runs embedded inside Lux.

use std::{
    collections::HashMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use hexgate_core::{
    HexError, HostActivePlaybackSession, HostImagePayload, HostLibrarySummary,
    HostProvisionUserRequest, HostUserAccessLimits, HostUserLibraryScope,
    HostUserProvisioningBridge, HostUserSummary, Result as HexResult,
};

use crate::{
    application::{hexgate::EmbeddedHexgateHandle, user_avatars::UserAvatarService},
    auth::users::{UserRecord, UserStore, UserStoreError, UserUpdate},
    domain::ids::UserId,
    storage::{Database, PLAYBACK_SESSION_STALE_AFTER_SECONDS, UserPlaybackPolicy},
};

const MAX_POSTER_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Synchronizes a Lux admin disable/enable action into embedded Hexgate's `emby_user_accounts`
/// and `emby_user_ban_states` tables and broadcasts an SSE update on the `emby` topic.
pub(crate) async fn sync_lux_user_disabled_state_to_hexgate(
    hexgate: &EmbeddedHexgateHandle,
    user_id: &str,
    username: &str,
    is_disabled: bool,
) {
    let message = if is_disabled {
        "disabled by admin"
    } else {
        "enabled by admin"
    };
    if let Err(error) = hexgate
        .state()
        .services
        .monitor
        .sync_host_user_disabled_state(user_id, username, is_disabled, message)
        .await
    {
        tracing::warn!(
            %error,
            user_id = %user_id,
            is_disabled,
            "failed to sync Lux user disabled state into embedded Hexgate"
        );
        return;
    }
    hexgate.state().emit_topic_event(
        "emby",
        serde_json::json!({ "user_id": user_id, "disabled": is_disabled }),
    );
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

    async fn set_user_enabled(&self, user_id: &str, enabled: bool, _reason: &str) -> HexResult<()> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let updated = self
            .users
            .update_user(
                trimmed,
                UserUpdate {
                    is_disabled: Some(!enabled),
                    ..Default::default()
                },
            )
            .await
            .map_err(map_user_store_err)?;
        if updated.is_none() {
            return Err(HexError::NotFound(format!("lux user {trimmed} not found")));
        }
        if !enabled {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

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
    async fn sync_lux_user_disabled_state_to_hexgate_clears_active_ban_and_records_disable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let hexgate =
            EmbeddedHexgateHandle::prepare(crate::application::hexgate::EmbeddedHexgateConfig {
                config_path: tmp.path().join("config.yaml"),
                db_path: tmp.path().join("hex.db"),
                playback_listen_addr: None,
            })
            .await
            .expect("prepare embedded hexgate");

        let pool = hexgate.state().db.pool();
        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, never_expires, enabled, created_at, updated_at) VALUES ('lux-u-1', 'viewer', 'Viewer', 0, 0, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .expect("insert emby_user_accounts");
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('lux-u-1', 'viewer', 'risk:multi_ip', 1, '3 IPs active', ?, ?, NULL)",
        )
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .expect("insert ban state");

        // Unbanning from Lux clears active HexGate ban and re-enables account row.
        sync_lux_user_disabled_state_to_hexgate(&hexgate, "lux-u-1", "viewer", false).await;

        let enabled: i64 = sqlx::query_scalar(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'lux-u-1'",
        )
        .fetch_one(pool)
        .await
        .expect("select enabled");
        assert_eq!(enabled, 1);

        let active_bans: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM emby_user_ban_states WHERE emby_user_id = 'lux-u-1' AND active = 1",
        )
        .fetch_one(pool)
        .await
        .expect("count active bans");
        assert_eq!(active_bans, 0);

        // Disabling from Lux marks HexGate account disabled and records admin_manual ban.
        sync_lux_user_disabled_state_to_hexgate(&hexgate, "lux-u-1", "viewer", true).await;

        let enabled_after: i64 = sqlx::query_scalar(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'lux-u-1'",
        )
        .fetch_one(pool)
        .await
        .expect("select enabled after disable");
        assert_eq!(enabled_after, 0);

        let manual_reason: Option<String> = sqlx::query_scalar(
            "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = 'lux-u-1' AND active = 1",
        )
        .fetch_optional(pool)
        .await
        .expect("select manual reason");
        assert_eq!(manual_reason.as_deref(), Some("admin_manual"));

        hexgate.shutdown().await;
    }
}
