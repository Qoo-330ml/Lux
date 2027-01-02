use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use serde_json::Value;
use tokio::{
    fs,
    sync::{Mutex, RwLock},
};
use tracing::info;
use uuid::Uuid;

use crate::{
    application::{
        danmaku::{DanmakuWriteError, danmaku_sidecar_path, fingerprint, validate_danmaku_xml},
        fs_atomic::{AtomicWriteError, AtomicWriteOptions, write_file_atomically},
        plugin_protocol::{
            ALLOWED_SUBTITLE_FORMATS, HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD,
            HOST_HEXPOOL_PROBE_LOOKUP_METHOD, HOST_HEXPOOL_PROBE_STATS_METHOD,
            HOST_HEXPOOL_PROBE_STATUS_METHOD, HOST_HEXPOOL_PROBE_SUBMIT_METHOD,
            HOST_ITEM_GET_METHOD, HOST_ITEM_LIST_METHOD, HOST_ITEM_UPSERT_CHAPTERS_METHOD,
            HOST_ITEM_UPSERT_RATINGS_METHOD, HOST_KV_DELETE_METHOD, HOST_KV_GET_METHOD,
            HOST_KV_LIST_METHOD, HOST_KV_SET_METHOD, HOST_LIBRARY_LIST_METHOD,
            HOST_METADATA_SEARCH_METHOD, HOST_NOTIFICATIONS_SEND_METHOD,
            HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD, HOST_P115_CLEAN_RECYCLE_BIN_METHOD,
            HOST_P115_CREATE_DIR_METHOD, HOST_P115_DELETE_FILES_METHOD,
            HOST_P115_GET_ACCOUNT_PROFILE_METHOD, HOST_P115_LIST_ACCOUNTS_METHOD,
            HOST_P115_LIST_DIR_ENTRIES_METHOD, HOST_P115_LIST_DIR_FILES_METHOD,
            HOST_P115_LIST_DIR_RECURSIVE_METHOD, HOST_P115_LIST_SHARE_RECURSIVE_METHOD,
            HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD, HOST_P115_SHARE_RECEIVE_METHOD,
            HOST_P115_SHARE_SEND_METHOD, HOST_PERMISSION_DENIED_CODE,
            HOST_PLAYBACK_MARK_PLAYED_METHOD, HOST_PLAYBACK_UPDATE_PROGRESS_METHOD,
            HOST_PLAYBACK_USER_STATE_METHOD, HOST_QUOTA_EXCEEDED_CODE,
            HOST_RUNTIME_PUBLIC_BASE_URL_METHOD, HOST_SIDECAR_WRITE_DANMAKU_METHOD,
            HOST_SIDECAR_WRITE_SUBTITLE_METHOD, HOST_STRM_DELETE_METHOD,
            HOST_STRM_TRIGGER_SCAN_METHOD, HOST_STRM_UPSERT_METHOD,
            HOST_TASK_REPORT_PROGRESS_METHOD, HOST_USERS_CREATE_METHOD, HOST_USERS_GET_METHOD,
            HOST_USERS_LIST_METHOD, HOST_USERS_RESOLVE_BY_USERNAME_METHOD,
            HOST_USERS_SET_BAN_STATE_METHOD, HOST_USERS_SET_EXPIRATION_METHOD,
            HOST_USERS_SET_GROUP_METHOD, HostHexPoolProbeBatchLookupEntry,
            HostHexPoolProbeBatchLookupRequest, HostHexPoolProbeBatchLookupResult,
            HostHexPoolProbeLookupRequest, HostHexPoolProbeLookupResult,
            HostHexPoolProbeStatsResult, HostHexPoolProbeStatusResult,
            HostHexPoolProbeSubmitDetail, HostHexPoolProbeSubmitRequest,
            HostHexPoolProbeSubmitResult, HostItemGetRequest, HostItemGetResult,
            HostItemListRequest, HostItemListResult, HostItemSummary,
            HostItemUpsertChaptersRequest, HostItemUpsertChaptersResult,
            HostItemUpsertRatingsRequest, HostItemUpsertRatingsResult, HostKvDeleteRequest,
            HostKvDeleteResult, HostKvGetRequest, HostKvGetResult, HostKvListEntry,
            HostKvListRequest, HostKvListResult, HostKvSetRequest, HostKvSetResult,
            HostLibraryListResult, HostLibrarySummary, HostMetadataSearchItem,
            HostMetadataSearchRequest, HostMetadataSearchResult, HostNotificationsSendRequest,
            HostNotificationsSendResult, HostOrganizerNamingConfigResult,
            HostP115AccountProfileResult, HostP115AccountSummary, HostP115CleanRecycleBinRequest,
            HostP115CleanRecycleBinResult, HostP115CreateDirRequest, HostP115CreateDirResult,
            HostP115DeleteFilesRequest, HostP115DeleteFilesResult, HostP115DirEntry,
            HostP115DriveFileEntry, HostP115DriveTreeFileEntry, HostP115GetAccountProfileRequest,
            HostP115ListAccountsResult, HostP115ListDirEntriesRequest,
            HostP115ListDirEntriesResult, HostP115ListDirFilesRequest, HostP115ListDirFilesResult,
            HostP115ListDirRecursiveRequest, HostP115ListDirRecursiveResult,
            HostP115ListShareRecursiveRequest, HostP115ListShareRecursiveResult,
            HostP115ResolveDownloadUrlRequest, HostP115ResolveDownloadUrlResult,
            HostP115ShareFileEntry, HostP115ShareReceiveRequest, HostP115ShareReceiveResult,
            HostP115ShareSendRequest, HostP115ShareSendResult, HostPlaybackMarkPlayedRequest,
            HostPlaybackUpdateProgressRequest, HostPlaybackUserStateEntry,
            HostPlaybackUserStateRequest, HostPlaybackUserStateResult, HostPlaybackWriteResult,
            HostRuntimePublicBaseUrlResult, HostSidecarWriteDanmakuRequest,
            HostSidecarWriteDanmakuResult, HostSidecarWriteSubtitleRequest,
            HostSidecarWriteSubtitleResult, HostStrmDeleteRequest, HostStrmDeleteResult,
            HostStrmTriggerScanRequest, HostStrmTriggerScanResult, HostStrmUpsertRequest,
            HostStrmUpsertResult, HostTaskReportProgressRequest, HostTaskReportProgressResult,
            HostUserMutationResult, HostUserRecord, HostUsersCreateRequest, HostUsersGetRequest,
            HostUsersListRequest, HostUsersListResult, HostUsersResolveByUsernameRequest,
            HostUsersSetBanStateRequest, HostUsersSetExpirationRequest, HostUsersSetGroupRequest,
            MAX_PLUGIN_KV_KEY_CHARS, MAX_PLUGIN_KV_TOTAL_BYTES, MAX_PLUGIN_KV_VALUE_BYTES,
            MAX_PLUGIN_STRM_CONTENT_BYTES, MAX_PLUGIN_STRM_SCAN_PATHS, MAX_SUBTITLE_BYTES,
            METADATA_SEARCH_CAPABILITY, MediaProbeRpcResult, PLUGIN_TYPE_METADATA, PluginRpcError,
            parse_plugin_strm_target, required_host_api_permission,
        },
        plugin_runtime::{HostPermissionsFuture, HostRpcFuture, HostRpcHandler, PluginCatalog},
        scanner::{IncrementalScanChange, ScanJobService},
        scraper::{ScraperItemType, ScraperSearchRequest, ScraperSearchResult},
        watch::ChangeKind,
        webhooks::{WebhookEventType, WebhookService},
    },
    auth::users::{UserRecord, UserStore, UserStoreError, UserUpdate},
    domain::ids::LibraryId,
    security::KeyedRateLimiter,
    storage::{
        Database, NewDanmakuTrack, NewMediaChapterMarker, PluginKvSetOutcome, StoredLibraryRoot,
        StoredPluginHostItem,
    },
};

pub(crate) type HostStrmScanFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<String>, PluginRpcError>> + Send + 'a>>;

pub(crate) trait HostStrmScanTrigger: Send + Sync + 'static {
    fn enqueue_incremental_strm_scan<'a>(
        &'a self,
        library_id: LibraryId,
        root_id: String,
        upsert_paths: Vec<String>,
        deleted_paths: Vec<String>,
    ) -> HostStrmScanFuture<'a>;
}

pub(crate) type HostMetadataSearchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HostMetadataSearchResult, PluginRpcError>> + Send + 'a>>;

pub(crate) trait HostMetadataSearcher: Send + Sync + 'static {
    fn search_metadata<'a>(
        &'a self,
        request: HostMetadataSearchRequest,
    ) -> HostMetadataSearchFuture<'a>;
}

pub(crate) type HostUserLookupFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<HostUserRecord>, PluginRpcError>> + Send + 'a>>;
pub(crate) type HostUserListFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HostUsersListResult, PluginRpcError>> + Send + 'a>>;
pub(crate) type HostUserMutationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HostUserRecord, PluginRpcError>> + Send + 'a>>;

/// Host-side bridge for controlled `host.users.*` plugin RPCs (ADR-059).
///
/// Implementations MUST forbid mutating administrator accounts (`is_admin == true`)
/// and MUST never return password hashes, tokens, or secrets.
pub(crate) trait HostUserLifecycleBridge: Send + Sync + 'static {
    fn get_user<'a>(&'a self, user_id: String) -> HostUserLookupFuture<'a>;
    fn resolve_by_username<'a>(&'a self, username: String) -> HostUserLookupFuture<'a>;
    fn list_users<'a>(&'a self, request: HostUsersListRequest) -> HostUserListFuture<'a>;
    fn create_user<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersCreateRequest,
    ) -> HostUserMutationFuture<'a>;
    fn set_expiration<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersSetExpirationRequest,
    ) -> HostUserMutationFuture<'a>;
    fn set_ban_state<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersSetBanStateRequest,
    ) -> HostUserMutationFuture<'a>;
    fn set_group<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersSetGroupRequest,
    ) -> HostUserMutationFuture<'a>;
}

pub(crate) type HostNotificationSendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HostNotificationsSendResult, PluginRpcError>> + Send + 'a>>;

/// Host-side bridge for `host.notifications.send` (ADR-059).
pub(crate) trait HostNotificationDispatcher: Send + Sync + 'static {
    fn send_notification<'a>(
        &'a self,
        plugin_id: String,
        request: HostNotificationsSendRequest,
    ) -> HostNotificationSendFuture<'a>;
}

pub(crate) type HostPublicBaseUrlFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<String>, PluginRpcError>> + Send + 'a>>;

/// Host-side bridge for `host.runtime.getPublicBaseUrl` (ADR-059).
pub(crate) trait HostRuntimeConfigReader: Send + Sync + 'static {
    fn public_base_url<'a>(&'a self) -> HostPublicBaseUrlFuture<'a>;
}

/// Concrete Lux bridge for `host.users.*`, backed by `UserStore` and optional embedded Hexgate
/// account metadata (`expires_at`, `group_id`).
pub(crate) struct LuxHostUserLifecycleBridge {
    users: UserStore,
    plugins: super::PluginService,
}

impl LuxHostUserLifecycleBridge {
    pub(crate) fn new(users: UserStore, plugins: super::PluginService) -> Self {
        Self { users, plugins }
    }

    fn extract_emby_account_expiry_timestamp(row: &hexgate_db::EmbyUserAccountRow) -> Option<i64> {
        if row.never_expires {
            None
        } else {
            row.expires_at
                .as_deref()
                .and_then(hexgate_db::parse_emby_account_expiry_end)
                .map(|dt| dt.timestamp())
        }
    }

    fn build_host_user_record(
        user: UserRecord,
        expires_at: Option<i64>,
        group_id: Option<String>,
    ) -> HostUserRecord {
        HostUserRecord {
            id: user.id.to_string(),
            username: user.username_normalized,
            display_name: user.display_name,
            role: if user.is_admin {
                "ADMIN".to_owned()
            } else {
                "USER".to_owned()
            },
            is_admin: user.is_admin,
            is_disabled: user.is_disabled,
            disabled_reason: (!user.disabled_reason.trim().is_empty())
                .then_some(user.disabled_reason),
            disabled_message: (!user.disabled_message.trim().is_empty())
                .then_some(user.disabled_message),
            disabled_at: user.disabled_at,
            expires_at,
            group_id,
            created_at: None,
        }
    }

    async fn project_user(&self, user: UserRecord) -> HostUserRecord {
        let user_id = user.id.to_string();
        let (expires_at, group_id) = if let Some(hexgate) = self.plugins.hexgate() {
            let monitor = &hexgate.state().services.monitor;
            let (account_result, group_result) = tokio::join!(
                monitor.get_user_by_id(&user_id),
                monitor.primary_group_id_for_user(&user_id),
            );
            let expires_at = account_result
                .ok()
                .flatten()
                .as_ref()
                .and_then(Self::extract_emby_account_expiry_timestamp);
            let group_id = group_result.ok().flatten();
            (expires_at, group_id)
        } else {
            (None, None)
        };
        Self::build_host_user_record(user, expires_at, group_id)
    }

    fn map_user_store_error(error: UserStoreError) -> PluginRpcError {
        match error {
            UserStoreError::InvalidUsername => rpc_error("INVALID_PARAMS", "invalid username"),
            UserStoreError::InvalidEmail => rpc_error("INVALID_PARAMS", "invalid email"),
            UserStoreError::InvalidUserId(_) => rpc_error("INVALID_PARAMS", "invalid userId"),
            UserStoreError::Password(_) => {
                rpc_error("INVALID_PARAMS", "password does not satisfy host policy")
            }
            UserStoreError::LastManager => rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                "cannot disable or modify the last administrator",
            ),
            UserStoreError::Storage(crate::storage::StorageError::Conflict(_)) => {
                rpc_error("USER_ALREADY_EXISTS", "username already exists")
            }
            _ => rpc_error("HOST_STORAGE_ERROR", "failed to access host user store"),
        }
    }
}

impl HostUserLifecycleBridge for LuxHostUserLifecycleBridge {
    fn get_user<'a>(&'a self, user_id: String) -> HostUserLookupFuture<'a> {
        Box::pin(async move {
            let user = self
                .users
                .find_by_id(&user_id)
                .await
                .map_err(Self::map_user_store_error)?;
            match user {
                Some(record) => Ok(Some(self.project_user(record).await)),
                None => Ok(None),
            }
        })
    }

    fn resolve_by_username<'a>(&'a self, username: String) -> HostUserLookupFuture<'a> {
        Box::pin(async move {
            let user = self
                .users
                .find_by_username(&username)
                .await
                .map_err(Self::map_user_store_error)?;
            match user {
                Some(record) => Ok(Some(self.project_user(record).await)),
                None => Ok(None),
            }
        })
    }

    fn list_users<'a>(&'a self, request: HostUsersListRequest) -> HostUserListFuture<'a> {
        Box::pin(async move {
            let limit = request.limit.unwrap_or(50).clamp(1, 200);
            let offset = request.offset;
            let sql_offset = i64::try_from(offset).unwrap_or(i64::MAX);
            let sql_limit = i64::from(limit);
            let (page_records, total_rows) = self
                .users
                .list_users_paginated(request.search.as_deref(), sql_offset, sql_limit)
                .await
                .map_err(Self::map_user_store_error)?;
            let total = u64::try_from(total_rows.max(0)).unwrap_or(0);
            let (accounts_by_id, groups_by_id) = if !page_records.is_empty()
                && let Some(hexgate) = self.plugins.hexgate()
            {
                let user_ids: Vec<String> = page_records
                    .iter()
                    .map(|record| record.id.to_string())
                    .collect();
                let monitor = &hexgate.state().services.monitor;
                let (accounts_res, groups_res) = tokio::join!(
                    monitor.get_users_by_ids(&user_ids),
                    monitor.primary_group_ids_for_users(&user_ids),
                );
                (
                    accounts_res.unwrap_or_default(),
                    groups_res.unwrap_or_default(),
                )
            } else {
                (HashMap::new(), HashMap::new())
            };
            let users = page_records
                .into_iter()
                .map(|record| {
                    let user_id = record.id.to_string();
                    let expires_at = accounts_by_id
                        .get(&user_id)
                        .and_then(Self::extract_emby_account_expiry_timestamp);
                    let group_id = groups_by_id.get(&user_id).cloned();
                    Self::build_host_user_record(record, expires_at, group_id)
                })
                .collect();
            Ok(HostUsersListResult {
                users,
                total,
                offset,
                limit,
            })
        })
    }

    fn create_user<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersCreateRequest,
    ) -> HostUserMutationFuture<'a> {
        Box::pin(async move {
            let expires_iso = match request.expires_at {
                Some(ts) => Some(format_unix_timestamp_rfc3339(ts)?),
                None => None,
            };
            let display_name = request
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(&request.username);
            // Plugins are strictly forbidden from creating administrator accounts.
            let created = self
                .users
                .create_user(&request.username, display_name, &request.password, false)
                .await
                .map_err(Self::map_user_store_error)?;
            let user_id = created.id.to_string();
            if let Some(hexgate) = self.plugins.hexgate() {
                let lifecycle_result: Result<(), PluginRpcError> = async {
                    let monitor = &hexgate.state().services.monitor;
                    if expires_iso.is_some() || request.group_id.is_some() {
                        monitor
                            .ensure_user_account_row(
                                &user_id,
                                &created.username_normalized,
                                &created.display_name,
                                !created.is_disabled,
                            )
                            .await
                            .map_err(|_| {
                                rpc_error(
                                    "HOST_STORAGE_ERROR",
                                    "failed to initialize user lifecycle record",
                                )
                            })?;
                    }
                    if let Some(iso) = expires_iso.as_deref() {
                        monitor
                            .set_user_expiry(&user_id, Some(iso), false)
                            .await
                            .map_err(|_| {
                                rpc_error("HOST_STORAGE_ERROR", "failed to set user expiration")
                            })?;
                    }
                    if let Some(group_id) = request.group_id.as_deref() {
                        monitor
                            .set_user_primary_group(&user_id, Some(group_id))
                            .await
                            .map_err(|err| match err {
                                hexgate_core::HexError::InvalidInput(msg) => {
                                    rpc_error("INVALID_PARAMS", msg)
                                }
                                _ => rpc_error("HOST_STORAGE_ERROR", "failed to set user group"),
                            })?;
                    }
                    Ok(())
                }
                .await;
                if let Err(err) = lifecycle_result {
                    let _ = self.users.delete_user(&user_id).await;
                    return Err(err);
                }
            }
            info!(
                plugin_id = %plugin_id,
                user_id = %user_id,
                username = %created.username_normalized,
                "plugin created non-admin user via host.users.create"
            );
            Ok(self.project_user(created).await)
        })
    }

    fn set_expiration<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersSetExpirationRequest,
    ) -> HostUserMutationFuture<'a> {
        Box::pin(async move {
            let user = self
                .users
                .find_by_id(&request.user_id)
                .await
                .map_err(Self::map_user_store_error)?
                .ok_or_else(|| rpc_error("USER_NOT_FOUND", "user not found"))?;
            if user.is_admin || user.can_manage_server {
                return Err(rpc_error(
                    HOST_PERMISSION_DENIED_CODE,
                    "plugins cannot mutate administrator accounts",
                ));
            }
            let hexgate = self.plugins.hexgate().ok_or_else(|| {
                rpc_error("HOST_UNAVAILABLE", "user expiration store is not available")
            })?;
            let user_id = user.id.to_string();
            let monitor = &hexgate.state().services.monitor;
            monitor
                .ensure_user_account_row(
                    &user_id,
                    &user.username_normalized,
                    &user.display_name,
                    !user.is_disabled,
                )
                .await
                .map_err(|_| {
                    rpc_error(
                        "HOST_STORAGE_ERROR",
                        "failed to initialize user lifecycle record",
                    )
                })?;
            let iso = match request.expires_at {
                Some(ts) => Some(format_unix_timestamp_rfc3339(ts)?),
                None => None,
            };
            monitor
                .set_user_expiry(&user_id, iso.as_deref(), false)
                .await
                .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update user expiration"))?;
            info!(
                plugin_id = %plugin_id,
                user_id = %user_id,
                expires_at = ?request.expires_at,
                "plugin updated user expiration via host.users.setExpiration"
            );
            Ok(self.project_user(user).await)
        })
    }

    fn set_ban_state<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersSetBanStateRequest,
    ) -> HostUserMutationFuture<'a> {
        Box::pin(async move {
            let user = self
                .users
                .find_by_id(&request.user_id)
                .await
                .map_err(Self::map_user_store_error)?
                .ok_or_else(|| rpc_error("USER_NOT_FOUND", "user not found"))?;
            if user.is_admin || user.can_manage_server {
                return Err(rpc_error(
                    HOST_PERMISSION_DENIED_CODE,
                    "plugins cannot mutate administrator accounts",
                ));
            }
            let reason = if request.disabled {
                request
                    .reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("plugin")
            } else {
                ""
            };
            let message = if request.disabled {
                request.message.as_deref().map(str::trim).unwrap_or("")
            } else {
                ""
            };
            let updated = self
                .users
                .update_user(
                    &request.user_id,
                    UserUpdate {
                        is_disabled: Some(request.disabled),
                        disabled_reason: Some(reason),
                        disabled_message: Some(message),
                        ..Default::default()
                    },
                )
                .await
                .map_err(Self::map_user_store_error)?
                .ok_or_else(|| rpc_error("USER_NOT_FOUND", "user not found"))?;
            if let Some(hexgate) = self.plugins.hexgate() {
                crate::application::hexgate_bridges::sync_lux_user_disabled_state_to_hexgate(
                    &hexgate,
                    &request.user_id,
                    &updated.username_normalized,
                    updated.is_disabled,
                )
                .await;
            }
            info!(
                plugin_id = %plugin_id,
                user_id = %request.user_id,
                disabled = updated.is_disabled,
                "plugin updated user ban state via host.users.setBanState"
            );
            Ok(self.project_user(updated).await)
        })
    }

    fn set_group<'a>(
        &'a self,
        plugin_id: String,
        request: HostUsersSetGroupRequest,
    ) -> HostUserMutationFuture<'a> {
        Box::pin(async move {
            let user = self
                .users
                .find_by_id(&request.user_id)
                .await
                .map_err(Self::map_user_store_error)?
                .ok_or_else(|| rpc_error("USER_NOT_FOUND", "user not found"))?;
            if user.is_admin || user.can_manage_server {
                return Err(rpc_error(
                    HOST_PERMISSION_DENIED_CODE,
                    "plugins cannot mutate administrator accounts",
                ));
            }
            let hexgate = self.plugins.hexgate().ok_or_else(|| {
                rpc_error("HOST_UNAVAILABLE", "user group store is not available")
            })?;
            let user_id = user.id.to_string();
            let group_id = request
                .group_id
                .as_deref()
                .map(str::trim)
                .filter(|g| !g.is_empty());
            hexgate
                .state()
                .services
                .monitor
                .set_user_primary_group(&user_id, group_id)
                .await
                .map_err(|err| match err {
                    hexgate_core::HexError::InvalidInput(msg) => rpc_error("INVALID_PARAMS", msg),
                    _ => rpc_error("HOST_STORAGE_ERROR", "failed to update user group"),
                })?;
            info!(
                plugin_id = %plugin_id,
                user_id = %user_id,
                group_id = ?group_id,
                "plugin updated user group via host.users.setGroup"
            );
            Ok(self.project_user(user).await)
        })
    }
}

const PLUGIN_NOTIFICATION_RATE_LIMIT_PER_WINDOW: u32 = 60;

/// Concrete Lux bridge for `host.notifications.send`, routing through `WebhookService`.
pub(crate) struct WebhookHostNotificationDispatcher {
    webhooks: WebhookService,
    rate_limiter: KeyedRateLimiter,
}

impl WebhookHostNotificationDispatcher {
    pub(crate) fn new(webhooks: WebhookService) -> Self {
        Self {
            webhooks,
            rate_limiter: KeyedRateLimiter::default(),
        }
    }
}

impl HostNotificationDispatcher for WebhookHostNotificationDispatcher {
    fn send_notification<'a>(
        &'a self,
        plugin_id: String,
        request: HostNotificationsSendRequest,
    ) -> HostNotificationSendFuture<'a> {
        Box::pin(async move {
            let limiter_key = format!("plugin-notify:{plugin_id}");
            if !self
                .rate_limiter
                .try_acquire(&limiter_key, PLUGIN_NOTIFICATION_RATE_LIMIT_PER_WINDOW)
                .await
            {
                return Err(rpc_error(
                    HOST_QUOTA_EXCEEDED_CODE,
                    "plugin notification rate limit exceeded",
                ));
            }
            let event_type = match request
                .event_type
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("account" | "user" | "billing" | "payment" | "payment_anomaly") => {
                    WebhookEventType::CloudAccount
                }
                Some("subscription" | "media_request") => WebhookEventType::CloudSubscription,
                Some("strm") => WebhookEventType::CloudStrm,
                Some("organizer") => WebhookEventType::CloudOrganizer,
                Some("upload") => WebhookEventType::CloudUpload,
                _ => WebhookEventType::CloudSystem,
            };
            let occurred_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .unwrap_or_default();
            let dedupe_key = match request
                .dedupe_key
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                Some(raw) => format!("plugin:{plugin_id}:{raw}"),
                None => format!("plugin:{plugin_id}:{}", Uuid::now_v7()),
            };
            let source_tag = format!("plugin:{plugin_id}");
            let event_id = self
                .webhooks
                .publish_cloud_event(
                    event_type,
                    &dedupe_key,
                    occurred_at,
                    request.title.trim(),
                    request.content.trim(),
                    request.image_url.as_deref(),
                    request.detail_url.as_deref(),
                    Some(source_tag.as_str()),
                )
                .await
                .map_err(|_| {
                    rpc_error(
                        "HOST_NOTIFICATION_ERROR",
                        "failed to dispatch notification through host pipeline",
                    )
                })?;
            info!(
                plugin_id = %plugin_id,
                event_type = event_type.as_str(),
                dispatched = event_id.is_some(),
                "plugin dispatched notification via host.notifications.send"
            );
            Ok(HostNotificationsSendResult {
                dispatched: event_id.is_some(),
                event_id,
            })
        })
    }
}

/// Concrete Lux bridge for `host.runtime.getPublicBaseUrl`.
pub(crate) struct DatabaseHostRuntimeConfigReader {
    database: Database,
}

impl DatabaseHostRuntimeConfigReader {
    pub(crate) fn new(database: Database) -> Self {
        Self { database }
    }
}

impl HostRuntimeConfigReader for DatabaseHostRuntimeConfigReader {
    fn public_base_url<'a>(&'a self) -> HostPublicBaseUrlFuture<'a> {
        Box::pin(async move {
            let value =
                self.database.public_base_url().await.map_err(|_| {
                    rpc_error("HOST_STORAGE_ERROR", "failed to read public base URL")
                })?;
            Ok(value.and_then(|raw| {
                let trimmed = raw.trim().trim_end_matches('/');
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }))
        })
    }
}

fn format_unix_timestamp_rfc3339(ts: i64) -> Result<String, PluginRpcError> {
    let dt = time::OffsetDateTime::from_unix_timestamp(ts)
        .map_err(|_| rpc_error("INVALID_PARAMS", "expiresAt timestamp is out of range"))?;
    dt.format(&time::format_description::well_known::Rfc3339)
        .map_err(|_| {
            rpc_error(
                "INVALID_PARAMS",
                "expiresAt timestamp could not be formatted",
            )
        })
}

/// Bridges `host.strm.triggerScan` to Lux's bounded incremental scanner (`ScanJobService`).
pub(crate) struct ScanJobHostStrmTrigger {
    scan_jobs: ScanJobService,
}

impl ScanJobHostStrmTrigger {
    pub(crate) fn new(scan_jobs: ScanJobService) -> Self {
        Self { scan_jobs }
    }
}

impl HostStrmScanTrigger for ScanJobHostStrmTrigger {
    fn enqueue_incremental_strm_scan<'a>(
        &'a self,
        library_id: LibraryId,
        root_id: String,
        upsert_paths: Vec<String>,
        deleted_paths: Vec<String>,
    ) -> HostStrmScanFuture<'a> {
        Box::pin(async move {
            let mut changes = Vec::with_capacity(upsert_paths.len() + deleted_paths.len());
            for relative_path in upsert_paths {
                changes.push(IncrementalScanChange {
                    root_id: root_id.clone(),
                    relative_path,
                    kind: ChangeKind::Modify,
                });
            }
            for relative_path in deleted_paths {
                changes.push(IncrementalScanChange {
                    root_id: root_id.clone(),
                    relative_path,
                    kind: ChangeKind::Remove,
                });
            }
            let job = self
                .scan_jobs
                .enqueue_incremental_changes(library_id, changes)
                .await
                .map_err(|error| rpc_error("HOST_SCAN_ERROR", error.to_string()))?;
            Ok(Some(job.id))
        })
    }
}

/// Bridges `host.metadata.search` to Lux's configured metadata scraper plugins + response cache.
pub(crate) struct ScraperHostMetadataSearcher {
    plugins: super::PluginService,
}

impl ScraperHostMetadataSearcher {
    pub(crate) fn new(plugins: super::PluginService) -> Self {
        Self { plugins }
    }
}

impl HostMetadataSearcher for ScraperHostMetadataSearcher {
    fn search_metadata<'a>(
        &'a self,
        request: HostMetadataSearchRequest,
    ) -> HostMetadataSearchFuture<'a> {
        Box::pin(async move {
            let item_type = match request.item_type.as_str() {
                "MOVIE" => ScraperItemType::Movie,
                "SERIES" => ScraperItemType::Series,
                _ => {
                    return Err(rpc_error(
                        "INVALID_PARAMS",
                        "itemType must be MOVIE or SERIES",
                    ));
                }
            };
            let language = request
                .language
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "zh-CN".to_owned());
            let limit = usize::try_from(request.limit.unwrap_or(10).clamp(1, 25)).unwrap_or(10);
            let search_req =
                ScraperSearchRequest::new(item_type, request.query.clone(), request.year, language);

            // Use the first enabled metadata plugin supporting `metadata.search`
            // (preferring `org.lux.tmdb` when available).
            let catalog = self.plugins.catalog_snapshot().await;
            let mut candidates: Vec<String> = catalog
                .plugins
                .iter()
                .filter(|plugin| {
                    plugin.manifest.plugin_type == PLUGIN_TYPE_METADATA
                        && plugin
                            .manifest
                            .capabilities
                            .iter()
                            .any(|cap| cap == METADATA_SEARCH_CAPABILITY)
                })
                .map(|plugin| plugin.manifest.id.clone())
                .collect();
            candidates.sort_by_key(|id| if id == super::TMDB_PLUGIN_ID { 0 } else { 1 });

            for plugin_id in candidates {
                if let Ok(client) = self.plugins.scraper_client(&plugin_id).await {
                    if !client.supports_item_type(item_type.as_str()) {
                        continue;
                    }
                    if let Ok(response) = client.search(search_req.clone()).await {
                        return Ok(project_host_metadata_search_result(
                            response.items,
                            &request.item_type,
                            client.provider_key(),
                            limit,
                        ));
                    }
                }
            }

            Ok(HostMetadataSearchResult {
                provider_key: String::new(),
                items: Vec::new(),
            })
        })
    }
}

fn project_host_metadata_search_result(
    items: Vec<ScraperSearchResult>,
    fallback_item_type: &str,
    default_provider: &str,
    limit: usize,
) -> HostMetadataSearchResult {
    let projected = items
        .into_iter()
        .take(limit)
        .filter_map(|item| {
            let title = item.title?.trim().to_owned();
            if title.is_empty() {
                return None;
            }
            let poster_url = item.image_url.and_then(|url| {
                let trimmed = url.trim();
                (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                    .then(|| trimmed.to_owned())
            });
            let overview = item.overview.and_then(|text| {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.chars().take(512).collect())
            });
            let item_type = item
                .item_type
                .as_deref()
                .map(|value| value.trim().to_ascii_uppercase())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| fallback_item_type.to_owned());
            let provider_id = item
                .provider_ids
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(default_provider))
                .or_else(|| {
                    item.provider_ids
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("tmdb"))
                })
                .or_else(|| item.provider_ids.iter().next())
                .map(|(_, value)| value.trim().to_owned())
                .unwrap_or_default();
            Some(HostMetadataSearchItem {
                provider_id,
                title,
                original_title: item
                    .original_title
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                year: item.production_year,
                overview,
                poster_url,
                item_type,
            })
        })
        .collect();
    HostMetadataSearchResult {
        provider_key: default_provider.to_owned(),
        items: projected,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginTaskProgressSnapshot {
    pub run_id: String,
    pub plugin_id: String,
    pub task_type: String,
    pub owner_id: String,
    pub progress: Option<u8>,
    pub message: Option<String>,
    pub processed: Option<u64>,
    pub total: Option<u64>,
}

const MAX_FINISHED_PLUGIN_TASK_RUNS: usize = 256;

#[derive(Default)]
struct PluginTaskTrackerState {
    active_by_slot: HashMap<(String, String, String), String>,
    runs: HashMap<String, PluginTaskProgressSnapshot>,
    finished_run_ids: VecDeque<String>,
}

/// Tracks active and recent generic v2 plugin task runs (`tasks.run`) and progress reports.
#[derive(Default)]
pub struct PluginTaskTracker {
    state: Mutex<PluginTaskTrackerState>,
}

impl PluginTaskTracker {
    pub async fn try_start(
        &self,
        plugin_id: &str,
        task_type: &str,
        owner_id: &str,
        run_id: &str,
    ) -> bool {
        let mut state = self.state.lock().await;
        let slot = (
            plugin_id.to_owned(),
            task_type.to_owned(),
            owner_id.to_owned(),
        );
        if state.active_by_slot.contains_key(&slot) {
            return false;
        }
        state.active_by_slot.insert(slot, run_id.to_owned());
        state.runs.insert(
            run_id.to_owned(),
            PluginTaskProgressSnapshot {
                run_id: run_id.to_owned(),
                plugin_id: plugin_id.to_owned(),
                task_type: task_type.to_owned(),
                owner_id: owner_id.to_owned(),
                progress: Some(0),
                message: None,
                processed: None,
                total: None,
            },
        );
        true
    }

    pub async fn finish(&self, plugin_id: &str, task_type: &str, owner_id: &str, run_id: &str) {
        let mut state = self.state.lock().await;
        let slot = (
            plugin_id.to_owned(),
            task_type.to_owned(),
            owner_id.to_owned(),
        );
        let removed_active = if state
            .active_by_slot
            .get(&slot)
            .is_some_and(|current| current == run_id)
        {
            state.active_by_slot.remove(&slot);
            true
        } else {
            false
        };
        if removed_active && state.runs.contains_key(run_id) {
            state.finished_run_ids.push_back(run_id.to_owned());
            while state.finished_run_ids.len() > MAX_FINISHED_PLUGIN_TASK_RUNS {
                if let Some(oldest_run_id) = state.finished_run_ids.pop_front() {
                    let still_active = state
                        .active_by_slot
                        .values()
                        .any(|active_id| active_id == &oldest_run_id);
                    if !still_active {
                        state.runs.remove(&oldest_run_id);
                    }
                }
            }
        }
    }

    pub async fn report_progress(
        &self,
        plugin_id: &str,
        request: &HostTaskReportProgressRequest,
    ) -> Result<(), PluginRpcError> {
        let mut state = self.state.lock().await;
        let Some(snapshot) = state.runs.get_mut(&request.run_id) else {
            return Err(rpc_error(
                "TASK_RUN_NOT_FOUND",
                "unknown or inactive plugin task runId",
            ));
        };
        if snapshot.plugin_id != plugin_id {
            return Err(rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                "plugin cannot report progress for another plugin's task run",
            ));
        }
        let slot = (
            snapshot.plugin_id.clone(),
            snapshot.task_type.clone(),
            snapshot.owner_id.clone(),
        );
        let is_active = state
            .active_by_slot
            .get(&slot)
            .is_some_and(|active| active == &request.run_id);
        if !is_active {
            return Err(rpc_error(
                "TASK_RUN_NOT_ACTIVE",
                "plugin task run is no longer active",
            ));
        }
        let Some(snapshot) = state.runs.get_mut(&request.run_id) else {
            return Err(rpc_error(
                "TASK_RUN_NOT_FOUND",
                "unknown or inactive plugin task runId",
            ));
        };
        if let Some(progress) = request.progress {
            snapshot.progress = Some(progress.min(100));
        }
        if let Some(message) = request.message.as_deref() {
            let trimmed: String = message.trim().chars().take(256).collect();
            snapshot.message = (!trimmed.is_empty()).then_some(trimmed);
        }
        if let Some(processed) = request.processed {
            snapshot.processed = Some(processed);
        }
        if let Some(total) = request.total {
            snapshot.total = Some(total);
        }
        info!(
            plugin_id = %plugin_id,
            run_id = %request.run_id,
            progress = ?snapshot.progress,
            processed = ?snapshot.processed,
            total = ?snapshot.total,
            "plugin reported task progress"
        );
        Ok(())
    }

    pub async fn snapshot(&self, run_id: &str) -> Option<PluginTaskProgressSnapshot> {
        self.state.lock().await.runs.get(run_id).cloned()
    }
}

/// Host-side handler for v2 Plugin -> Host reverse JSON-RPC calls.
pub(crate) struct PluginHostApiHandler {
    database: Database,
    catalog: Arc<RwLock<Arc<PluginCatalog>>>,
    task_tracker: Arc<PluginTaskTracker>,
    runtime_cache: Arc<RwLock<super::PluginRuntimeCache>>,
    metadata_dir: Arc<std::sync::RwLock<Option<PathBuf>>>,
    strm_scan_trigger: Arc<std::sync::RwLock<Option<Arc<dyn HostStrmScanTrigger>>>>,
    metadata_searcher: Arc<std::sync::RwLock<Option<Arc<dyn HostMetadataSearcher>>>>,
    user_lifecycle: Arc<std::sync::RwLock<Option<Arc<dyn HostUserLifecycleBridge>>>>,
    notification_dispatcher: Arc<std::sync::RwLock<Option<Arc<dyn HostNotificationDispatcher>>>>,
    runtime_config_reader: Arc<std::sync::RwLock<Option<Arc<dyn HostRuntimeConfigReader>>>>,
    hexgate: Arc<std::sync::RwLock<Option<crate::application::hexgate::EmbeddedHexgateHandle>>>,
    hexpool_http: Option<reqwest::Client>,
}

impl PluginHostApiHandler {
    pub(crate) fn new(
        database: Database,
        catalog: Arc<RwLock<Arc<PluginCatalog>>>,
        task_tracker: Arc<PluginTaskTracker>,
        runtime_cache: Arc<RwLock<super::PluginRuntimeCache>>,
    ) -> Self {
        let hexpool_http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(5))
            .user_agent("lux-hexpool-probe-proxy/1")
            .build()
            .ok();
        Self {
            database,
            catalog,
            task_tracker,
            runtime_cache,
            metadata_dir: Arc::new(std::sync::RwLock::new(None)),
            strm_scan_trigger: Arc::new(std::sync::RwLock::new(None)),
            metadata_searcher: Arc::new(std::sync::RwLock::new(None)),
            user_lifecycle: Arc::new(std::sync::RwLock::new(None)),
            notification_dispatcher: Arc::new(std::sync::RwLock::new(None)),
            runtime_config_reader: Arc::new(std::sync::RwLock::new(None)),
            hexgate: Arc::new(std::sync::RwLock::new(None)),
            hexpool_http,
        }
    }

    pub(crate) fn set_metadata_dir(&self, metadata_dir: PathBuf) {
        if let Ok(mut guard) = self.metadata_dir.write() {
            *guard = Some(metadata_dir);
        }
    }

    fn metadata_dir(&self) -> Option<PathBuf> {
        self.metadata_dir
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub(crate) fn set_strm_scan_trigger(&self, trigger: Option<Arc<dyn HostStrmScanTrigger>>) {
        if let Ok(mut guard) = self.strm_scan_trigger.write() {
            *guard = trigger;
        }
    }

    pub(crate) fn set_metadata_searcher(&self, searcher: Option<Arc<dyn HostMetadataSearcher>>) {
        if let Ok(mut guard) = self.metadata_searcher.write() {
            *guard = searcher;
        }
    }

    pub(crate) fn set_user_lifecycle(&self, bridge: Option<Arc<dyn HostUserLifecycleBridge>>) {
        if let Ok(mut guard) = self.user_lifecycle.write() {
            *guard = bridge;
        }
    }

    pub(crate) fn set_notification_dispatcher(
        &self,
        dispatcher: Option<Arc<dyn HostNotificationDispatcher>>,
    ) {
        if let Ok(mut guard) = self.notification_dispatcher.write() {
            *guard = dispatcher;
        }
    }

    pub(crate) fn set_runtime_config_reader(
        &self,
        reader: Option<Arc<dyn HostRuntimeConfigReader>>,
    ) {
        if let Ok(mut guard) = self.runtime_config_reader.write() {
            *guard = reader;
        }
    }

    pub(crate) fn set_hexgate(
        &self,
        hexgate: Option<crate::application::hexgate::EmbeddedHexgateHandle>,
    ) {
        if let Ok(mut guard) = self.hexgate.write() {
            *guard = hexgate;
        }
    }

    fn require_hexgate(
        &self,
    ) -> Result<crate::application::hexgate::EmbeddedHexgateHandle, PluginRpcError> {
        self.hexgate
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error(
                    "HOST_UNAVAILABLE",
                    "embedded Hexgate runtime is not available on this edition",
                )
            })
    }

    async fn cached_granted_host_api(&self, plugin_id: &str) -> Arc<[String]> {
        let observed_generation = {
            let cache = self.runtime_cache.read().await;
            match cache.get_granted_host_api(plugin_id) {
                Ok(grants) => return grants,
                Err(generation) => generation,
            }
        };
        let Ok(grants) = self.database.plugin_granted_host_api(plugin_id).await else {
            // Fail closed on transient storage errors without poisoning the cache.
            return Arc::from([]);
        };
        let shared: Arc<[String]> = Arc::from(grants);
        let mut cache = self.runtime_cache.write().await;
        cache.insert_granted_host_api(
            plugin_id.to_owned(),
            Arc::clone(&shared),
            observed_generation,
        );
        shared
    }

    async fn effective_permissions(&self, plugin_id: &str) -> Vec<String> {
        let declared = {
            let catalog = self.catalog.read().await;
            catalog
                .get(plugin_id)
                .map(|plugin| plugin.manifest.permissions.host_api.clone())
                .unwrap_or_default()
        };
        if declared.is_empty() {
            return Vec::new();
        }
        let granted = self.cached_granted_host_api(plugin_id).await;
        declared
            .into_iter()
            .filter(|permission| granted.iter().any(|entry| entry == permission))
            .collect()
    }

    async fn require_permission(
        &self,
        plugin_id: &str,
        method: &str,
    ) -> Result<(), PluginRpcError> {
        let Some(required) = required_host_api_permission(method) else {
            return Err(rpc_error(
                "METHOD_NOT_FOUND",
                format!("unknown host RPC method: {method}"),
            ));
        };
        let is_declared = {
            let catalog = self.catalog.read().await;
            catalog.get(plugin_id).is_some_and(|plugin| {
                plugin
                    .manifest
                    .permissions
                    .host_api
                    .iter()
                    .any(|permission| permission == required)
            })
        };
        if !is_declared {
            return Err(rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                format!("missing approved hostApi permission '{required}' for {method}"),
            ));
        }
        let granted = self.cached_granted_host_api(plugin_id).await;
        if granted.iter().any(|permission| permission == required) {
            Ok(())
        } else {
            Err(rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                format!("missing approved hostApi permission '{required}' for {method}"),
            ))
        }
    }

    async fn dispatch(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        self.require_permission(plugin_id, method).await?;
        match method {
            HOST_KV_GET_METHOD => self.kv_get(plugin_id, params).await,
            HOST_KV_SET_METHOD => self.kv_set(plugin_id, params).await,
            HOST_KV_DELETE_METHOD => self.kv_delete(plugin_id, params).await,
            HOST_KV_LIST_METHOD => self.kv_list(plugin_id, params).await,
            HOST_LIBRARY_LIST_METHOD => self.library_list().await,
            HOST_ITEM_GET_METHOD => self.item_get(params).await,
            HOST_ITEM_LIST_METHOD => self.item_list(params).await,
            HOST_PLAYBACK_USER_STATE_METHOD => self.playback_user_state(params).await,
            HOST_PLAYBACK_MARK_PLAYED_METHOD => self.playback_mark_played(plugin_id, params).await,
            HOST_PLAYBACK_UPDATE_PROGRESS_METHOD => {
                self.playback_update_progress(plugin_id, params).await
            }
            HOST_SIDECAR_WRITE_SUBTITLE_METHOD => {
                self.sidecar_write_subtitle(plugin_id, params).await
            }
            HOST_SIDECAR_WRITE_DANMAKU_METHOD => {
                self.sidecar_write_danmaku(plugin_id, params).await
            }
            HOST_ITEM_UPSERT_CHAPTERS_METHOD => self.item_upsert_chapters(plugin_id, params).await,
            HOST_ITEM_UPSERT_RATINGS_METHOD => self.item_upsert_ratings(plugin_id, params).await,
            HOST_TASK_REPORT_PROGRESS_METHOD => self.task_report_progress(plugin_id, params).await,
            HOST_STRM_UPSERT_METHOD => self.strm_upsert(plugin_id, params).await,
            HOST_STRM_DELETE_METHOD => self.strm_delete(plugin_id, params).await,
            HOST_STRM_TRIGGER_SCAN_METHOD => self.strm_trigger_scan(plugin_id, params).await,
            HOST_METADATA_SEARCH_METHOD => self.metadata_search(params).await,
            HOST_USERS_GET_METHOD => self.users_get(params).await,
            HOST_USERS_LIST_METHOD => self.users_list(params).await,
            HOST_USERS_RESOLVE_BY_USERNAME_METHOD => self.users_resolve_by_username(params).await,
            HOST_USERS_CREATE_METHOD => self.users_create(plugin_id, params).await,
            HOST_USERS_SET_EXPIRATION_METHOD => self.users_set_expiration(plugin_id, params).await,
            HOST_USERS_SET_BAN_STATE_METHOD => self.users_set_ban_state(plugin_id, params).await,
            HOST_USERS_SET_GROUP_METHOD => self.users_set_group(plugin_id, params).await,
            HOST_NOTIFICATIONS_SEND_METHOD => self.notifications_send(plugin_id, params).await,
            HOST_RUNTIME_PUBLIC_BASE_URL_METHOD => self.runtime_get_public_base_url().await,
            HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD => self.organizer_get_naming_config().await,
            HOST_P115_LIST_ACCOUNTS_METHOD => self.p115_list_accounts().await,
            HOST_P115_GET_ACCOUNT_PROFILE_METHOD => self.p115_get_account_profile(params).await,
            HOST_P115_CREATE_DIR_METHOD => self.p115_create_dir(params).await,
            HOST_P115_LIST_SHARE_RECURSIVE_METHOD => self.p115_list_share_recursive(params).await,
            HOST_P115_SHARE_RECEIVE_METHOD => self.p115_share_receive(params).await,
            HOST_P115_SHARE_SEND_METHOD => self.p115_share_send(params).await,
            HOST_P115_LIST_DIR_FILES_METHOD => self.p115_list_dir_files(params).await,
            HOST_P115_LIST_DIR_ENTRIES_METHOD => self.p115_list_dir_entries(params).await,
            HOST_P115_LIST_DIR_RECURSIVE_METHOD => self.p115_list_dir_recursive(params).await,
            HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD => self.p115_resolve_download_url(params).await,
            HOST_P115_DELETE_FILES_METHOD => self.p115_delete_files(params).await,
            HOST_P115_CLEAN_RECYCLE_BIN_METHOD => self.p115_clean_recycle_bin(params).await,
            HOST_HEXPOOL_PROBE_STATUS_METHOD => self.hexpool_probe_status().await,
            HOST_HEXPOOL_PROBE_STATS_METHOD => self.hexpool_probe_stats().await,
            HOST_HEXPOOL_PROBE_LOOKUP_METHOD => self.hexpool_probe_lookup(params).await,
            HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD => self.hexpool_probe_batch_lookup(params).await,
            HOST_HEXPOOL_PROBE_SUBMIT_METHOD => self.hexpool_probe_submit(params).await,
            _ => Err(rpc_error(
                "METHOD_NOT_FOUND",
                format!("unknown host RPC method: {method}"),
            )),
        }
    }

    async fn kv_get(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvGetRequest = parse_params(params)?;
        validate_kv_key(&request.key)?;
        let entry = self
            .database
            .plugin_kv_get(plugin_id, &request.key)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to read plugin KV"))?;
        let result = match entry {
            Some(entry) => {
                let value = serde_json::from_str::<Value>(&entry.value_json).unwrap_or(Value::Null);
                HostKvGetResult {
                    found: true,
                    value: Some(value),
                    updated_at: Some(entry.updated_at),
                }
            }
            None => HostKvGetResult {
                found: false,
                value: None,
                updated_at: None,
            },
        };
        to_result_value(result)
    }

    async fn kv_set(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvSetRequest = parse_params(params)?;
        validate_kv_key(&request.key)?;
        let value_json = serde_json::to_string(&request.value)
            .map_err(|error| rpc_error("INVALID_PARAMS", error.to_string()))?;
        if value_json.len() > MAX_PLUGIN_KV_VALUE_BYTES {
            return Err(rpc_error(
                HOST_QUOTA_EXCEEDED_CODE,
                format!("plugin KV value exceeds {MAX_PLUGIN_KV_VALUE_BYTES} bytes"),
            ));
        }
        match self
            .database
            .plugin_kv_set(
                plugin_id,
                &request.key,
                &value_json,
                MAX_PLUGIN_KV_TOTAL_BYTES,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to write plugin KV"))?
        {
            PluginKvSetOutcome::Stored { bytes } => {
                to_result_value(HostKvSetResult { ok: true, bytes })
            }
            PluginKvSetOutcome::QuotaExceeded => Err(rpc_error(
                HOST_QUOTA_EXCEEDED_CODE,
                format!("plugin KV total quota ({MAX_PLUGIN_KV_TOTAL_BYTES} bytes) exceeded"),
            )),
        }
    }

    async fn kv_delete(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvDeleteRequest = parse_params(params)?;
        validate_kv_key(&request.key)?;
        let deleted = self
            .database
            .plugin_kv_delete(plugin_id, &request.key)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to delete plugin KV"))?;
        to_result_value(HostKvDeleteResult { deleted })
    }

    async fn kv_list(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvListRequest = if params.is_null() {
            HostKvListRequest::default()
        } else {
            parse_params(params)?
        };
        if let Some(prefix) = request.prefix.as_deref()
            && !prefix.is_empty()
        {
            validate_kv_key(prefix)?;
        }
        if let Some(cursor) = request.cursor.as_deref()
            && !cursor.is_empty()
        {
            validate_kv_key(cursor)?;
        }
        let limit = request.limit.unwrap_or(50).clamp(1, 100);
        let (entries, next_cursor) = self
            .database
            .plugin_kv_list(
                plugin_id,
                request.prefix.as_deref().filter(|value| !value.is_empty()),
                request.cursor.as_deref().filter(|value| !value.is_empty()),
                limit,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list plugin KV"))?;
        to_result_value(HostKvListResult {
            keys: entries
                .into_iter()
                .map(|entry| HostKvListEntry {
                    key: entry.key,
                    bytes: usize::try_from(entry.value_bytes.max(0)).unwrap_or(0),
                    updated_at: entry.updated_at,
                })
                .collect(),
            next_cursor,
        })
    }

    async fn library_list(&self) -> Result<Value, PluginRpcError> {
        let libraries = self
            .database
            .list_libraries()
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list libraries"))?;
        to_result_value(HostLibraryListResult {
            libraries: libraries
                .into_iter()
                .map(|library| HostLibrarySummary {
                    id: library.id,
                    name: library.name,
                    library_type: library.kind,
                    enabled: library.is_enabled,
                })
                .collect(),
        })
    }

    async fn item_get(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostItemGetRequest = parse_params(params)?;
        let item_id = request.item_id.trim();
        if item_id.is_empty() || item_id.len() > 128 {
            return Err(rpc_error("INVALID_PARAMS", "invalid itemId"));
        }
        let item = self
            .database
            .plugin_host_get_item(item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to load media item"))?;
        to_result_value(HostItemGetResult {
            item: item.map(project_host_item),
        })
    }

    async fn item_list(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostItemListRequest = if params.is_null() {
            HostItemListRequest::default()
        } else {
            parse_params(params)?
        };
        let offset = request.offset.unwrap_or(0).max(0);
        let limit = request.limit.unwrap_or(50).clamp(1, 100);
        let (items, total) = self
            .database
            .plugin_host_list_items(
                request
                    .library_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                request
                    .item_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                request
                    .parent_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                offset,
                limit,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list media items"))?;
        to_result_value(HostItemListResult {
            items: items.into_iter().map(project_host_item).collect(),
            total,
        })
    }

    async fn playback_user_state(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostPlaybackUserStateRequest = parse_params(params)?;
        let user_id = request.user_id.trim();
        if user_id.is_empty() || user_id.len() > 128 {
            return Err(rpc_error("INVALID_PARAMS", "invalid userId"));
        }
        if request.item_ids.len() > 100 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "itemIds may contain at most 100 entries",
            ));
        }
        let states_map = self
            .database
            .list_user_item_states(user_id, &request.item_ids)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to read user playback state"))?;
        let mut states = Vec::with_capacity(states_map.len());
        for item_id in &request.item_ids {
            if let Some(state) = states_map.get(item_id) {
                states.push(HostPlaybackUserStateEntry {
                    item_id: item_id.clone(),
                    played: state.is_played,
                    position_ticks: state.position_ticks,
                    play_count: state.play_count,
                    favorite: state.is_favorite,
                    last_played_at: state.last_played_at,
                });
            }
        }
        to_result_value(HostPlaybackUserStateResult {
            user_id: user_id.to_owned(),
            states,
        })
    }

    async fn task_report_progress(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostTaskReportProgressRequest = parse_params(params)?;
        self.task_tracker
            .report_progress(plugin_id, &request)
            .await?;
        to_result_value(HostTaskReportProgressResult { accepted: true })
    }

    async fn playback_mark_played(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostPlaybackMarkPlayedRequest = parse_params(params)?;
        let user_id = validate_id("userId", &request.user_id)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        let exists = self
            .database
            .plugin_host_user_and_item_exist(user_id, item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to validate playback target"))?;
        if !exists {
            return Err(rpc_error("HOST_NOT_FOUND", "user or media item not found"));
        }
        self.database
            .set_user_item_played(user_id, item_id, request.played)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update played state"))?;
        let state = self
            .database
            .list_user_item_states(user_id, &[item_id.to_owned()])
            .await
            .map_err(|_| {
                rpc_error(
                    "HOST_STORAGE_ERROR",
                    "failed to read updated playback state",
                )
            })?;
        let position_ticks = state
            .get(item_id)
            .map(|entry| entry.position_ticks)
            .unwrap_or(0);
        info!(
            plugin_id = %plugin_id,
            user_id = %user_id,
            item_id = %item_id,
            played = request.played,
            "plugin updated user played state via host.playback.markPlayed"
        );
        to_result_value(HostPlaybackWriteResult {
            ok: true,
            item_id: item_id.to_owned(),
            played: request.played,
            position_ticks,
        })
    }

    async fn playback_update_progress(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostPlaybackUpdateProgressRequest = parse_params(params)?;
        let user_id = validate_id("userId", &request.user_id)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        if request.position_ticks < 0 || request.position_ticks > i64::MAX / 2 {
            return Err(rpc_error("INVALID_PARAMS", "positionTicks out of range"));
        }
        let exists = self
            .database
            .plugin_host_user_and_item_exist(user_id, item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to validate playback target"))?;
        if !exists {
            return Err(rpc_error("HOST_NOT_FOUND", "user or media item not found"));
        }
        let (played, position_ticks) = self
            .database
            .plugin_host_update_user_playback_progress(
                user_id,
                item_id,
                request.position_ticks,
                request.played,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update playback progress"))?;
        info!(
            plugin_id = %plugin_id,
            user_id = %user_id,
            item_id = %item_id,
            position_ticks,
            played,
            "plugin updated playback progress via host.playback.updateProgress"
        );
        to_result_value(HostPlaybackWriteResult {
            ok: true,
            item_id: item_id.to_owned(),
            played,
            position_ticks,
        })
    }

    async fn sidecar_write_subtitle(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostSidecarWriteSubtitleRequest = parse_params(params)?;
        let metadata_dir = self.metadata_dir();
        let written = write_item_subtitle_sidecar(
            &self.database,
            metadata_dir.as_deref(),
            SubtitleSidecarWriteInput {
                item_id: &request.item_id,
                media_source_id: None,
                language: &request.language,
                format: &request.format,
                content: &request.content,
                title: request.title.as_deref(),
                is_default: request.default,
                is_forced: request.forced,
                overwrite: request.overwrite,
            },
        )
        .await
        .map_err(SubtitleSidecarWriteError::into_rpc_error)?;

        info!(
            plugin_id = %plugin_id,
            item_id = %written.item_id,
            media_source_id = %written.media_source_id,
            language = %written.language,
            format = %written.format,
            bytes = written.bytes,
            stream_index = written.stream_index,
            "plugin wrote external subtitle via host.sidecar.writeSubtitle"
        );
        to_result_value(written)
    }

    async fn sidecar_write_danmaku(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostSidecarWriteDanmakuRequest = parse_params(params)?;
        let item_id = validate_id("itemId", &request.item_id)?.to_owned();
        let overwrite = request.overwrite;
        let xml_bytes = request.xml.into_bytes();
        let (bytes, digest) = tokio::task::spawn_blocking(move || {
            validate_danmaku_xml(&xml_bytes)?;
            let digest = fingerprint(&xml_bytes);
            Ok::<_, crate::application::danmaku::DanmakuXmlError>((xml_bytes, digest))
        })
        .await
        .map_err(|_| rpc_error("HOST_IO_ERROR", "danmaku XML validation task failed"))?
        .map_err(|error| rpc_error("INVALID_PARAMS", format!("invalid danmaku XML: {error}")))?;

        let source = self
            .database
            .plugin_host_primary_media_source(&item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to resolve media source"))?
            .ok_or_else(|| {
                rpc_error("HOST_NOT_FOUND", "media item has no writable media source")
            })?;

        let write_target = crate::application::metadata_writeback::item_metadata_write_target(
            &self.database,
            &item_id,
        )
        .await
        .map_err(|_| {
            rpc_error(
                "HOST_STORAGE_ERROR",
                "failed to resolve metadata write target",
            )
        })?;
        let metadata_dir = self.metadata_dir();

        let (sidecar_abs, sidecar_rel, mirror_path) = if write_target.is_metadata_only() {
            let _ = resolve_safe_media_root_and_parent(&source.root_path, &source.relative_path)
                .await?;
            let metadata_root = metadata_dir.as_deref().ok_or_else(|| {
                rpc_error("HOST_IO_ERROR", "metadata directory is not configured")
            })?;
            let (abs, logical) = crate::application::metadata_paths::metadata_managed_danmaku_path(
                metadata_root,
                &item_id,
                &source.source_id,
            )
            .map_err(|_| rpc_error("HOST_UNSAFE_PATH", "danmaku metadata path is invalid"))?;
            crate::application::metadata_paths::ensure_safe_metadata_write_target(
                metadata_root,
                &abs,
            )
            .await
            .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to prepare danmaku metadata path"))?;
            (abs, logical, None)
        } else {
            let (abs, rel) =
                resolve_safe_danmaku_sidecar_path(&source.root_path, &source.relative_path).await?;
            let mirror = if write_target.mirrors_to_metadata_dir() {
                metadata_dir.as_deref().and_then(|root| {
                    crate::application::metadata_paths::metadata_managed_danmaku_path(
                        root,
                        &item_id,
                        &source.source_id,
                    )
                    .ok()
                    .map(|(mirror_abs, _)| (root.to_path_buf(), mirror_abs))
                })
            } else {
                None
            };
            (abs, rel, mirror)
        };

        DanmakuWriteError::write_validated_xml(&sidecar_abs, &bytes, overwrite)
            .await
            .map_err(|error| match error {
                DanmakuWriteError::AlreadyExists => rpc_error(
                    "HOST_CONFLICT",
                    "danmaku sidecar already exists (set overwrite=true to replace)",
                ),
                DanmakuWriteError::SymlinkTarget => {
                    rpc_error("HOST_UNSAFE_PATH", "danmaku target cannot be a symlink")
                }
                DanmakuWriteError::InvalidXml(xml_error) => rpc_error(
                    "INVALID_PARAMS",
                    format!("invalid danmaku XML: {xml_error}"),
                ),
                DanmakuWriteError::Io(_) => {
                    rpc_error("HOST_IO_ERROR", "failed to write danmaku sidecar")
                }
            })?;
        if let Some((metadata_root, mirror_abs)) = mirror_path
            && crate::application::metadata_paths::ensure_safe_metadata_write_target(
                &metadata_root,
                &mirror_abs,
            )
            .await
            .is_ok()
        {
            let _ = DanmakuWriteError::write_validated_xml(&mirror_abs, &bytes, true).await;
        }

        let track_id = Uuid::now_v7().to_string();
        self.database
            .upsert_danmaku_track(NewDanmakuTrack {
                id: &track_id,
                media_source_id: &source.source_id,
                relative_path: &sidecar_rel,
                provider: Some(plugin_id),
                provider_anime_id: None,
                provider_episode_id: None,
                fingerprint: Some(&digest),
                status: "READY",
                error_code: None,
            })
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to index danmaku sidecar"))?;

        info!(
            plugin_id = %plugin_id,
            item_id = %item_id,
            media_source_id = %source.source_id,
            bytes = bytes.len(),
            "plugin wrote danmaku sidecar via host.sidecar.writeDanmaku"
        );
        to_result_value(HostSidecarWriteDanmakuResult {
            ok: true,
            item_id,
            media_source_id: source.source_id,
            bytes: bytes.len(),
        })
    }

    async fn item_upsert_chapters(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostItemUpsertChaptersRequest = parse_params(params)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        if request.chapters.len() > 16 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "chapters may contain at most 16 markers",
            ));
        }
        let mut seen_types = HashSet::with_capacity(request.chapters.len());
        let mut markers = Vec::with_capacity(request.chapters.len());
        let mut intro_start = None;
        let mut intro_end = None;
        for (index, chapter) in request.chapters.into_iter().enumerate() {
            if chapter.start_position_ticks < 0 || chapter.start_position_ticks > i64::MAX / 2 {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "startPositionTicks out of range",
                ));
            }
            let name = chapter.name.trim();
            if name.is_empty() || name.chars().count() > 256 || name.chars().any(char::is_control) {
                return Err(rpc_error("INVALID_PARAMS", "chapter name is invalid"));
            }
            let marker_type = normalize_chapter_marker_type(&chapter.marker_type)?;
            if !seen_types.insert(marker_type) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    format!("duplicate chapter markerType: {marker_type}"),
                ));
            }
            if marker_type == "INTRO_START" {
                intro_start = Some(chapter.start_position_ticks);
            } else if marker_type == "INTRO_END" {
                intro_end = Some(chapter.start_position_ticks);
            }
            let confidence = chapter.confidence.unwrap_or(1.0);
            if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "chapter confidence must be between 0.0 and 1.0",
                ));
            }
            markers.push(NewMediaChapterMarker {
                start_position_ticks: chapter.start_position_ticks,
                name: Some(name.to_owned()),
                marker_type: marker_type.to_owned(),
                chapter_index: index as i64,
                confidence,
            });
        }
        if let (Some(start), Some(end)) = (intro_start, intro_end)
            && end <= start
        {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "IntroEnd must be greater than IntroStart",
            ));
        }

        let source = self
            .database
            .plugin_host_primary_media_source(item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to resolve media source"))?
            .ok_or_else(|| rpc_error("HOST_NOT_FOUND", "media item has no media source"))?;

        let count = markers.len();
        self.database
            .replace_detected_media_chapters(&source.source_id, plugin_id, &[], &markers)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to persist chapters"))?;

        info!(
            plugin_id = %plugin_id,
            item_id = %item_id,
            media_source_id = %source.source_id,
            count,
            "plugin updated chapters via host.item.upsertChapters"
        );
        to_result_value(HostItemUpsertChaptersResult {
            ok: true,
            item_id: item_id.to_owned(),
            media_source_id: source.source_id,
            count,
        })
    }

    async fn item_upsert_ratings(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostItemUpsertRatingsRequest = parse_params(params)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        if request.ratings.len() > 64 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "ratings may contain at most 64 entries",
            ));
        }
        let mut normalized_entries = Vec::with_capacity(request.ratings.len());
        for entry in &request.ratings {
            let source = entry.source.trim();
            if source.is_empty()
                || source.chars().count() > 64
                || source.chars().any(char::is_control)
            {
                return Err(rpc_error("INVALID_PARAMS", "invalid rating source"));
            }
            let max_value = entry.max_value.unwrap_or(10.0);
            if !max_value.is_finite() || max_value <= 0.0 || max_value > 100.0 {
                return Err(rpc_error("INVALID_PARAMS", "invalid rating maxValue"));
            }
            if !entry.value.is_finite() || entry.value < 0.0 || entry.value > max_value {
                return Err(rpc_error("INVALID_PARAMS", "rating value out of range"));
            }
            if let Some(votes) = entry.votes
                && votes < 0
            {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "rating votes must be non-negative",
                ));
            }
            let scaled = (entry.value / max_value) * 10.0;
            normalized_entries.push((source.to_owned(), scaled, entry.default));
        }
        let primary = if let Some(explicit) = request.rating {
            if !explicit.is_finite() || !(0.0..=10.0).contains(&explicit) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "rating must be between 0.0 and 10.0",
                ));
            }
            let source = normalized_entries
                .iter()
                .find(|(_, _, is_default)| *is_default)
                .or_else(|| normalized_entries.last())
                .map(|(source, _, _)| source.as_str())
                .unwrap_or(plugin_id);
            Some((explicit, source.to_owned()))
        } else {
            normalized_entries
                .iter()
                .find(|(_, _, is_default)| *is_default)
                .or_else(|| normalized_entries.last())
                .map(|(source, score, _)| (*score, source.clone()))
        };
        let Some((score, source)) = primary else {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "at least one rating or ratings entry is required",
            ));
        };
        let updated = self
            .database
            .plugin_host_update_item_rating(item_id, score, &source)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update item rating"))?;
        if !updated {
            return Err(rpc_error("HOST_NOT_FOUND", "media item not found"));
        }
        info!(
            plugin_id = %plugin_id,
            item_id = %item_id,
            rating = score,
            rating_source = %source,
            "plugin updated item rating via host.item.upsertRatings"
        );
        to_result_value(HostItemUpsertRatingsResult {
            ok: true,
            item_id: item_id.to_owned(),
            updated_rating: Some(score),
            ratings_count: normalized_entries.len().max(1),
        })
    }

    async fn resolve_target_library_root(
        &self,
        library_id: &str,
    ) -> Result<(LibraryId, StoredLibraryRoot), PluginRpcError> {
        let library_id_trimmed = validate_id("libraryId", library_id)?;
        let parsed_library_id = library_id_trimmed
            .parse::<LibraryId>()
            .map_err(|_| rpc_error("INVALID_PARAMS", "libraryId must be a valid UUID"))?;
        let roots = self
            .database
            .list_library_roots(library_id_trimmed)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list library roots"))?;
        if roots.is_empty() {
            return Err(rpc_error(
                "HOST_NOT_FOUND",
                "library has no configured root directory",
            ));
        }
        let selected = roots
            .iter()
            .find(|root| root.is_available && root.is_writable)
            .or_else(|| roots.iter().find(|root| root.is_available))
            .or_else(|| roots.first())
            .cloned()
            .ok_or_else(|| rpc_error("HOST_NOT_FOUND", "library root missing"))?;
        Ok((parsed_library_id, selected))
    }

    async fn strm_upsert(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostStrmUpsertRequest = parse_params(params)?;
        let (_, root) = self
            .resolve_target_library_root(&request.library_id)
            .await?;
        let (clean_rel, rel_components) =
            validate_plugin_strm_relative_path(&request.relative_path)?;
        let content_line = validate_plugin_owned_strm_content(plugin_id, &request.content)?;
        let payload = format!("{content_line}\n");

        let root_path = PathBuf::from(&root.canonical_path);
        let plugin_id_owned = plugin_id.to_owned();
        let overwrite = request.overwrite;
        let (target_abs, existed) = tokio::task::spawn_blocking(move || {
            let canonical_root = std::fs::canonicalize(&root_path)
                .map_err(|_| rpc_error("HOST_NOT_FOUND", "library root is unavailable on disk"))?;
            let (file_name, parent_segments) = rel_components
                .split_last()
                .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "relativePath is empty"))?;
            let mut cursor = canonical_root.clone();
            for segment in parent_segments {
                cursor.push(segment);
                match std::fs::symlink_metadata(&cursor) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(rpc_error(
                                "HOST_UNSAFE_PATH",
                                "parent directory cannot traverse a symlink",
                            ));
                        }
                        if !meta.is_dir() {
                            return Err(rpc_error(
                                "HOST_CONFLICT",
                                "a non-directory file blocks the parent path",
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&cursor).map_err(|_| {
                            rpc_error("HOST_IO_ERROR", "failed to create parent directory")
                        })?;
                    }
                    Err(_) => {
                        return Err(rpc_error(
                            "HOST_IO_ERROR",
                            "failed to inspect parent directory",
                        ));
                    }
                }
            }
            let canonical_parent = std::fs::canonicalize(&cursor)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to canonicalize parent dir"))?;
            if !canonical_parent.starts_with(&canonical_root) {
                return Err(rpc_error(
                    "HOST_UNSAFE_PATH",
                    "resolved parent escapes library root",
                ));
            }
            let target_abs = canonical_parent.join(file_name);
            let existed = match std::fs::symlink_metadata(&target_abs) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(rpc_error(
                            "HOST_UNSAFE_PATH",
                            "target path must be a regular file",
                        ));
                    }
                    if overwrite {
                        let canonical_target =
                            std::fs::canonicalize(&target_abs).map_err(|_| {
                                rpc_error("HOST_IO_ERROR", "failed to canonicalize target file")
                            })?;
                        if !canonical_target.starts_with(&canonical_root)
                            || canonical_target == canonical_root
                        {
                            return Err(rpc_error(
                                "HOST_UNSAFE_PATH",
                                "target file escapes library root",
                            ));
                        }
                        verify_existing_strm_ownership(
                            &canonical_target,
                            meta.len(),
                            &plugin_id_owned,
                            "cannot overwrite .strm file not owned by this plugin",
                        )?;
                    }
                    true
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => {
                    return Err(rpc_error(
                        "HOST_IO_ERROR",
                        "failed to inspect target .strm path",
                    ));
                }
            };
            Ok::<_, PluginRpcError>((target_abs, existed))
        })
        .await
        .map_err(|_| rpc_error("HOST_IO_ERROR", "strm path validation task failed"))??;

        let bytes = payload.as_bytes();
        write_file_atomically(
            &target_abs,
            bytes,
            AtomicWriteOptions {
                temp_suffix: "strm.tmp",
                reject_symlink_target: true,
                overwrite: request.overwrite,
                private_mode_0600: false,
                require_parent_and_name: true,
            },
        )
        .await
        .map_err(|error| match error {
            AtomicWriteError::AlreadyExists(_) => rpc_error(
                "HOST_CONFLICT",
                ".strm file already exists (set overwrite=true to replace)",
            ),
            AtomicWriteError::SymlinkTarget(_) => {
                rpc_error("HOST_UNSAFE_PATH", ".strm target cannot be a symlink")
            }
            AtomicWriteError::InvalidPath(_) => {
                rpc_error("HOST_UNSAFE_PATH", ".strm target path is invalid")
            }
            AtomicWriteError::Io { .. } => rpc_error("HOST_IO_ERROR", "failed to write .strm file"),
        })?;

        info!(
            plugin_id = %plugin_id,
            library_id = %request.library_id,
            created = !existed,
            bytes = bytes.len(),
            "plugin wrote .strm file via host.strm.upsert"
        );
        to_result_value(HostStrmUpsertResult {
            ok: true,
            library_id: request.library_id,
            relative_path: clean_rel,
            bytes: bytes.len(),
            created: !existed,
        })
    }

    async fn strm_delete(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostStrmDeleteRequest = parse_params(params)?;
        let (_, root) = self
            .resolve_target_library_root(&request.library_id)
            .await?;
        let (clean_rel, rel_components) =
            validate_plugin_strm_relative_path(&request.relative_path)?;
        let plugin_id_owned = plugin_id.to_owned();
        let root_path = PathBuf::from(&root.canonical_path);

        let deleted = tokio::task::spawn_blocking(move || {
            let canonical_root = std::fs::canonicalize(&root_path)
                .map_err(|_| rpc_error("HOST_NOT_FOUND", "library root is unavailable on disk"))?;
            let mut target = canonical_root.clone();
            for segment in &rel_components {
                target.push(segment);
            }
            let meta = match std::fs::symlink_metadata(&target) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok::<_, PluginRpcError>(false);
                }
                Err(_) => {
                    return Err(rpc_error(
                        "HOST_IO_ERROR",
                        "failed to inspect target .strm file",
                    ));
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(rpc_error(
                    "HOST_UNSAFE_PATH",
                    "target path is not a regular file",
                ));
            }
            let canonical_target = std::fs::canonicalize(&target)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to canonicalize target file"))?;
            if !canonical_target.starts_with(&canonical_root) || canonical_target == canonical_root
            {
                return Err(rpc_error(
                    "HOST_UNSAFE_PATH",
                    "target file escapes library root",
                ));
            }
            verify_existing_strm_ownership(
                &canonical_target,
                meta.len(),
                &plugin_id_owned,
                "cannot delete .strm file not owned by this plugin",
            )?;
            std::fs::remove_file(&canonical_target)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to remove .strm file"))?;
            let mut current = canonical_target.parent().map(Path::to_path_buf);
            while let Some(dir) = current {
                if dir == canonical_root || !dir.starts_with(&canonical_root) {
                    break;
                }
                match std::fs::remove_dir(&dir) {
                    Ok(()) => {
                        current = dir.parent().map(Path::to_path_buf);
                    }
                    Err(_) => break,
                }
            }
            Ok(true)
        })
        .await
        .map_err(|_| rpc_error("HOST_IO_ERROR", "strm delete task failed"))??;

        info!(
            plugin_id = %plugin_id,
            library_id = %request.library_id,
            deleted,
            "plugin deleted .strm file via host.strm.delete"
        );
        to_result_value(HostStrmDeleteResult {
            ok: true,
            deleted,
            library_id: request.library_id,
            relative_path: clean_rel,
        })
    }

    async fn strm_trigger_scan(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostStrmTriggerScanRequest = parse_params(params)?;
        let total_requested = request.paths.len() + request.deleted_paths.len();
        if total_requested == 0 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "paths or deletedPaths must not be empty",
            ));
        }
        if total_requested > MAX_PLUGIN_STRM_SCAN_PATHS {
            return Err(rpc_error(
                "INVALID_PARAMS",
                format!(
                    "paths + deletedPaths exceeds maximum batch size of {MAX_PLUGIN_STRM_SCAN_PATHS}"
                ),
            ));
        }
        let (library_id, root) = self
            .resolve_target_library_root(&request.library_id)
            .await?;
        let mut upsert_paths = Vec::with_capacity(request.paths.len());
        let mut seen_upserts = HashSet::with_capacity(request.paths.len());
        for raw_path in &request.paths {
            let clean = validate_plugin_scan_relative_path(raw_path)?;
            if seen_upserts.insert(clean.clone()) {
                upsert_paths.push(clean);
            }
        }
        let mut deleted_paths = Vec::with_capacity(request.deleted_paths.len());
        let mut seen_deletes = HashSet::with_capacity(request.deleted_paths.len());
        for raw_path in &request.deleted_paths {
            let clean = validate_plugin_scan_relative_path(raw_path)?;
            if seen_deletes.insert(clean.clone()) {
                deleted_paths.push(clean);
            }
        }
        let trigger = self
            .strm_scan_trigger
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error(
                    "HOST_UNAVAILABLE",
                    "incremental scan trigger is not available",
                )
            })?;
        let queued_paths = upsert_paths.len() + deleted_paths.len();
        let job_id = trigger
            .enqueue_incremental_strm_scan(library_id, root.id, upsert_paths, deleted_paths)
            .await?;
        info!(
            plugin_id = %plugin_id,
            library_id = %request.library_id,
            queued_paths,
            job_id = ?job_id,
            "plugin enqueued incremental scan via host.strm.triggerScan"
        );
        to_result_value(HostStrmTriggerScanResult {
            ok: true,
            library_id: request.library_id,
            job_id,
            queued_paths,
        })
    }

    async fn metadata_search(&self, params: Value) -> Result<Value, PluginRpcError> {
        let mut request: HostMetadataSearchRequest = parse_params(params)?;
        let query = request.query.trim();
        if query.is_empty() || query.chars().count() > 200 || query.chars().any(char::is_control) {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "query must be 1-200 non-control characters",
            ));
        }
        request.query = query.to_owned();
        let item_type = request.item_type.trim().to_ascii_uppercase();
        if !matches!(item_type.as_str(), "MOVIE" | "SERIES") {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "itemType must be MOVIE or SERIES",
            ));
        }
        request.item_type = item_type;
        if let Some(year) = request.year
            && !(1850..=2150).contains(&year)
        {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "year must be between 1850 and 2150",
            ));
        }
        if let Some(language) = request.language.as_deref() {
            let trimmed = language.trim();
            if trimmed.len() > 32 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error("INVALID_PARAMS", "invalid language tag"));
            }
            request.language = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        request.limit = Some(request.limit.unwrap_or(10).clamp(1, 25));

        let searcher = self
            .metadata_searcher
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error("HOST_UNAVAILABLE", "host metadata search is not available")
            })?;
        let result = searcher.search_metadata(request).await?;
        to_result_value(result)
    }

    fn require_user_lifecycle(&self) -> Result<Arc<dyn HostUserLifecycleBridge>, PluginRpcError> {
        self.user_lifecycle
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error(
                    "HOST_UNAVAILABLE",
                    "host user lifecycle bridge is not available",
                )
            })
    }

    async fn users_get(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostUsersGetRequest = parse_params(params)?;
        let user_id = validate_host_identifier(&request.user_id, "userId", 128)?;
        let bridge = self.require_user_lifecycle()?;
        let user = bridge.get_user(user_id).await?;
        to_result_value(serde_json::json!({ "user": user }))
    }

    async fn users_resolve_by_username(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostUsersResolveByUsernameRequest = parse_params(params)?;
        let username = validate_host_identifier(&request.username, "username", 64)?;
        let bridge = self.require_user_lifecycle()?;
        let user = bridge.resolve_by_username(username).await?;
        to_result_value(serde_json::json!({ "user": user }))
    }

    async fn users_list(&self, params: Value) -> Result<Value, PluginRpcError> {
        let mut request: HostUsersListRequest = parse_params(params)?;
        if let Some(search) = request.search.as_deref() {
            let trimmed = search.trim();
            if trimmed.chars().count() > 128 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "search must be at most 128 non-control characters",
                ));
            }
            request.search = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        request.limit = Some(request.limit.unwrap_or(50).clamp(1, 200));
        let bridge = self.require_user_lifecycle()?;
        let result = bridge.list_users(request).await?;
        to_result_value(result)
    }

    async fn users_create(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let mut request: HostUsersCreateRequest = parse_params(params)?;
        request.username = validate_host_identifier(&request.username, "username", 64)?;
        if request.password.is_empty()
            || request.password.chars().count() > 128
            || request.password.chars().any(char::is_control)
        {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "password must be 1-128 non-control characters",
            ));
        }
        if let Some(display_name) = request.display_name.as_deref() {
            let trimmed = display_name.trim();
            if trimmed.chars().count() > 128 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "displayName must be at most 128 non-control characters",
                ));
            }
            request.display_name = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(group_id) = request.group_id.as_deref() {
            let clean = validate_host_identifier(group_id, "groupId", 128)?;
            request.group_id = Some(clean);
        }
        if let Some(ts) = request.expires_at {
            let _ = format_unix_timestamp_rfc3339(ts)?;
        }
        let bridge = self.require_user_lifecycle()?;
        let user = bridge.create_user(plugin_id.to_owned(), request).await?;
        to_result_value(HostUserMutationResult { user })
    }

    async fn users_set_expiration(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let mut request: HostUsersSetExpirationRequest = parse_params(params)?;
        request.user_id = validate_host_identifier(&request.user_id, "userId", 128)?;
        if let Some(ts) = request.expires_at {
            let _ = format_unix_timestamp_rfc3339(ts)?;
        }
        let bridge = self.require_user_lifecycle()?;
        let user = bridge.set_expiration(plugin_id.to_owned(), request).await?;
        to_result_value(HostUserMutationResult { user })
    }

    async fn users_set_ban_state(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let mut request: HostUsersSetBanStateRequest = parse_params(params)?;
        request.user_id = validate_host_identifier(&request.user_id, "userId", 128)?;
        if let Some(reason) = request.reason.as_deref() {
            let trimmed = reason.trim();
            if trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "reason must be at most 64 non-control characters",
                ));
            }
            request.reason = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(message) = request.message.as_deref() {
            let trimmed = message.trim();
            if trimmed.chars().count() > 512 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "message must be at most 512 non-control characters",
                ));
            }
            request.message = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        let bridge = self.require_user_lifecycle()?;
        let user = bridge.set_ban_state(plugin_id.to_owned(), request).await?;
        to_result_value(HostUserMutationResult { user })
    }

    async fn users_set_group(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let mut request: HostUsersSetGroupRequest = parse_params(params)?;
        request.user_id = validate_host_identifier(&request.user_id, "userId", 128)?;
        if let Some(group_id) = request.group_id.as_deref() {
            let trimmed = group_id.trim();
            if trimmed.is_empty() {
                request.group_id = None;
            } else {
                request.group_id = Some(validate_host_identifier(trimmed, "groupId", 128)?);
            }
        }
        let bridge = self.require_user_lifecycle()?;
        let user = bridge.set_group(plugin_id.to_owned(), request).await?;
        to_result_value(HostUserMutationResult { user })
    }

    async fn notifications_send(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let mut request: HostNotificationsSendRequest = parse_params(params)?;
        let title = request.title.trim();
        if title.is_empty() || title.chars().count() > 200 || title.chars().any(char::is_control) {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "title must be 1-200 non-control characters",
            ));
        }
        request.title = title.to_owned();
        let content = request.content.trim();
        if content.is_empty() || content.chars().count() > 4000 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "content must be 1-4000 characters",
            ));
        }
        request.content = content.to_owned();
        if let Some(event_type) = request.event_type.as_deref() {
            let trimmed = event_type.trim();
            if trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "eventType must be at most 64 non-control characters",
                ));
            }
            request.event_type = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(image_url) = request.image_url.as_deref() {
            request.image_url = validate_optional_http_url(image_url, "imageUrl")?;
        }
        if let Some(detail_url) = request.detail_url.as_deref() {
            request.detail_url = validate_optional_http_url(detail_url, "detailUrl")?;
        }
        if let Some(dedupe_key) = request.dedupe_key.as_deref() {
            let trimmed = dedupe_key.trim();
            if trimmed.chars().count() > 128 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "dedupeKey must be at most 128 non-control characters",
                ));
            }
            request.dedupe_key = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        let dispatcher = self
            .notification_dispatcher
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error(
                    "HOST_UNAVAILABLE",
                    "host notification dispatcher is not available",
                )
            })?;
        let result = dispatcher
            .send_notification(plugin_id.to_owned(), request)
            .await?;
        to_result_value(result)
    }

    async fn runtime_get_public_base_url(&self) -> Result<Value, PluginRpcError> {
        let public_base_url = if let Some(reader) = self
            .runtime_config_reader
            .read()
            .ok()
            .and_then(|guard| guard.clone())
        {
            reader.public_base_url().await?
        } else {
            self.database
                .public_base_url()
                .await
                .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to read public base URL"))?
                .and_then(|raw| {
                    let trimmed = raw.trim().trim_end_matches('/');
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                })
        };
        to_result_value(HostRuntimePublicBaseUrlResult { public_base_url })
    }

    async fn organizer_get_naming_config(&self) -> Result<Value, PluginRpcError> {
        let hexgate = self.require_hexgate()?;
        let cfg = hexgate.state().config_snapshot();
        let movie_raw = cfg.organizer.movie_template.trim();
        let movie_template = if movie_raw.is_empty() {
            hexgate_server::hexgate_organizer::DEFAULT_MOVIE_TEMPLATE.to_owned()
        } else {
            movie_raw.to_owned()
        };
        let tv_raw = cfg.organizer.tv_template.trim();
        let tv_template = if tv_raw.is_empty() {
            hexgate_server::hexgate_organizer::DEFAULT_TV_TEMPLATE.to_owned()
        } else {
            hexgate_server::hexgate_organizer::normalize_default_tv_template(tv_raw).to_owned()
        };
        let language = if cfg.organizer.tmdb_language.trim().is_empty() {
            "zh-CN".to_owned()
        } else {
            cfg.organizer.tmdb_language.trim().to_owned()
        };
        let region = if cfg.organizer.region.trim().is_empty() {
            "CN".to_owned()
        } else {
            cfg.organizer.region.trim().to_owned()
        };
        to_result_value(HostOrganizerNamingConfigResult {
            available: true,
            movie_template,
            tv_template,
            language,
            region,
        })
    }

    fn resolve_p115_driver(
        &self,
        account_name: Option<&str>,
    ) -> Result<(String, Arc<hexgate_server::hexgate_p115::Driver115>), PluginRpcError> {
        let clean_name = validate_p115_optional_account_name(account_name)?;
        let hexgate = self.require_hexgate()?;
        let pool = &hexgate.state().pool115;
        pool.resolve_driver_with_name(clean_name.as_deref())
            .ok_or_else(|| {
                if clean_name.is_some() {
                    rpc_error(
                        "P115_ACCOUNT_NOT_FOUND",
                        "requested 115 account was not found in host pool",
                    )
                } else {
                    rpc_error(
                        "P115_ACCOUNT_UNAVAILABLE",
                        "no configured 115 account is available in host pool",
                    )
                }
            })
    }

    async fn p115_list_accounts(&self) -> Result<Value, PluginRpcError> {
        let hexgate = self.require_hexgate()?;
        let pool = &hexgate.state().pool115;
        let primary_name = pool.resolve_driver_with_name(None).map(|(name, _)| name);
        let now_ts = crate::clock::unix_timestamp();
        let accounts = pool
            .list_account_summaries()
            .into_iter()
            .map(|summary| HostP115AccountSummary {
                is_primary: primary_name.as_deref() == Some(summary.name.as_str()),
                name: summary.name,
                uid_masked: summary.uid_masked.unwrap_or_default(),
                enabled: summary.enabled && summary.available,
                is_guest: summary.is_guest,
                vip_active: summary
                    .vip_expire_at
                    .is_some_and(|exp| exp == i64::MAX || exp > now_ts),
            })
            .collect();
        to_result_value(HostP115ListAccountsResult { accounts })
    }

    async fn p115_get_account_profile(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115GetAccountProfileRequest = parse_params(params)?;
        let (account_name, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let info = driver
            .get_account_info()
            .await
            .map_err(map_hexgate_p115_error)?;
        to_result_value(HostP115AccountProfileResult {
            account_name,
            user_id: info.user_id,
            user_name: info.user_name,
            is_vip: info.is_vip || info.forever,
            space_total: info.total_size,
            space_used: info.used_size,
        })
    }

    async fn p115_create_dir(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115CreateDirRequest = parse_params(params)?;
        let parent_cid = validate_p115_numeric_id(&request.parent_cid, "parentCid", true)?;
        let name = validate_p115_dir_name(&request.name)?;
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let cid = driver
            .mkdir_paced(&parent_cid, &name)
            .await
            .map_err(map_hexgate_p115_error)?;
        to_result_value(HostP115CreateDirResult { cid })
    }

    async fn p115_list_share_recursive(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ListShareRecursiveRequest = parse_params(params)?;
        let share_code = validate_p115_share_code(&request.share_code)?;
        let receive_code = validate_p115_receive_code(&request.receive_code, false)?;
        let max_depth = usize::try_from(request.max_depth.unwrap_or(4).clamp(1, 8)).unwrap_or(4);
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let (share_title, files) = driver
            .list_share_files_recursive_with_title(&share_code, &receive_code, max_depth)
            .await
            .map_err(map_hexgate_p115_error)?;
        let entries = files
            .into_iter()
            .map(|file| HostP115ShareFileEntry {
                file_id: file.id,
                rel_dir: rel_dir_from_share_path(&file.path),
                name: file.name,
                size: u64::try_from(file.size.max(0)).unwrap_or(0),
                sha1: file.sha1,
                is_dir: file.is_dir,
            })
            .collect();
        to_result_value(HostP115ListShareRecursiveResult {
            share_title,
            files: entries,
        })
    }

    async fn p115_share_receive(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ShareReceiveRequest = parse_params(params)?;
        let share_code = validate_p115_share_code(&request.share_code)?;
        let receive_code = validate_p115_receive_code(&request.receive_code, false)?;
        let dst_dir_id = validate_p115_numeric_id(&request.dst_dir_id, "dstDirId", false)?;
        let file_ids = validate_p115_file_ids(&request.file_ids, "fileIds")?;
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        driver
            .receive_share_selective_paced(&share_code, &receive_code, &dst_dir_id, &file_ids)
            .await
            .map_err(map_hexgate_p115_error)?;
        to_result_value(HostP115ShareReceiveResult { ok: true })
    }

    async fn p115_share_send(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ShareSendRequest = parse_params(params)?;
        let file_ids = validate_p115_file_ids(&request.file_ids, "fileIds")?;
        let receive_code = match request.receive_code.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Some(validate_p115_receive_code(raw, true)?),
            _ => None,
        };
        let share_duration_days = match request.share_duration_days {
            None => None,
            Some(-1) => Some(-1_i32),
            Some(days) if (1..=3650).contains(&days) => Some(i32::try_from(days).unwrap_or(7)),
            Some(_) => {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "shareDurationDays must be -1 (permanent) or between 1 and 3650",
                ));
            }
        };
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let opts = hexgate_server::hexgate_p115::ShareSendOptions {
            user_id: None,
            receive_code,
            share_duration_days,
        };
        let info = driver
            .share_send(&file_ids, Some(&opts))
            .await
            .map_err(map_hexgate_p115_error)?;
        to_result_value(HostP115ShareSendResult {
            share_code: info.share_code,
            receive_code: info.receive_code,
            share_url: info.share_url,
            share_id: info.share_id,
        })
    }

    async fn p115_list_dir_files(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ListDirFilesRequest = parse_params(params)?;
        let cid = validate_p115_numeric_id(&request.cid, "cid", false)?;
        let limit = usize::try_from(request.limit.unwrap_or(200).clamp(1, 500)).unwrap_or(200);
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let files = driver
            .list_flat_files_in_dir(&cid)
            .await
            .map_err(map_hexgate_p115_error)?;
        let entries = files
            .into_iter()
            .take(limit)
            .map(|file| HostP115DriveFileEntry {
                fid: file.id,
                pick_code: file.pick_code,
                name: file.name,
                size: u64::try_from(file.size.max(0)).unwrap_or(0),
                sha1: file.sha1,
                updated_at: file.modified_at.map(|dt| dt.timestamp()).unwrap_or(0),
            })
            .collect();
        to_result_value(HostP115ListDirFilesResult { files: entries })
    }

    async fn p115_list_dir_entries(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ListDirEntriesRequest = parse_params(params)?;
        let cid = validate_p115_numeric_id(&request.cid, "cid", true)?;
        let offset = usize::try_from(request.offset.unwrap_or(0).min(100_000)).unwrap_or(0);
        let limit = usize::try_from(request.limit.unwrap_or(200).clamp(1, 500)).unwrap_or(200);
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let (items, total) = driver
            .list_dir_page(&cid, offset, limit)
            .await
            .map_err(map_hexgate_p115_error)?;
        let entries = items
            .into_iter()
            .map(|item| {
                let (fid, entry_cid) = if item.is_dir {
                    (String::new(), item.id)
                } else {
                    (item.id, item.parent_id)
                };
                HostP115DirEntry {
                    fid,
                    cid: entry_cid,
                    pick_code: item.pick_code,
                    name: item.name,
                    size: u64::try_from(item.size.max(0)).unwrap_or(0),
                    sha1: item.sha1,
                    is_dir: item.is_dir,
                    updated_at: item.modified_at.map(|dt| dt.timestamp()).unwrap_or(0),
                }
            })
            .collect();
        to_result_value(HostP115ListDirEntriesResult {
            entries,
            total: u64::try_from(total).unwrap_or(u64::MAX),
        })
    }

    async fn p115_list_dir_recursive(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ListDirRecursiveRequest = parse_params(params)?;
        let cid = validate_p115_numeric_id(&request.cid, "cid", false)?;
        let max_depth = usize::try_from(request.max_depth.unwrap_or(4).clamp(1, 8)).unwrap_or(4);
        let max_files =
            usize::try_from(request.max_files.unwrap_or(2000).clamp(1, 5000)).unwrap_or(2000);
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let (items, truncated) = driver
            .list_dir_recursive_paced(&cid, max_depth, max_files)
            .await
            .map_err(map_hexgate_p115_error)?;
        let files = items
            .into_iter()
            .map(|(item, rel_dir)| HostP115DriveTreeFileEntry {
                file_id: item.id,
                parent_cid: item.parent_id,
                pick_code: item.pick_code,
                name: item.name,
                rel_dir,
                size: u64::try_from(item.size.max(0)).unwrap_or(0),
                sha1: item.sha1,
            })
            .collect();
        to_result_value(HostP115ListDirRecursiveResult { files, truncated })
    }

    async fn p115_resolve_download_url(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115ResolveDownloadUrlRequest = parse_params(params)?;
        let pick_code = validate_p115_pick_code(&request.pick_code)?;
        let user_agent = validate_p115_user_agent(request.user_agent.as_deref())?;
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let info = driver
            .resolve_download_paced(&pick_code, &user_agent)
            .await
            .map_err(map_hexgate_p115_error)?;
        let url = info.url.trim().to_owned();
        if !super::validate_strm_resolver_url(&url) {
            return Err(rpc_error(
                "P115_UPSTREAM_ERROR",
                "115 download endpoint returned an invalid URL",
            ));
        }
        to_result_value(HostP115ResolveDownloadUrlResult { url })
    }

    async fn p115_delete_files(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115DeleteFilesRequest = parse_params(params)?;
        let file_ids = validate_p115_file_ids(&request.file_ids, "fileIds")?;
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        driver
            .delete_files_paced(&file_ids)
            .await
            .map_err(map_hexgate_p115_error)?;
        to_result_value(HostP115DeleteFilesResult {
            ok: true,
            deleted_count: file_ids.len(),
        })
    }

    async fn p115_clean_recycle_bin(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostP115CleanRecycleBinRequest = parse_params(params)?;
        let password = match request.password.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
                    return Err(rpc_error(
                        "INVALID_PARAMS",
                        "password must be at most 64 non-control characters",
                    ));
                }
                trimmed.to_owned()
            }
            None => String::new(),
        };
        let explicit_rids = match request.rids {
            Some(ids) if !ids.is_empty() => {
                if ids.len() > 200 {
                    return Err(rpc_error(
                        "INVALID_PARAMS",
                        "rids must contain at most 200 entries",
                    ));
                }
                let mut clean = Vec::with_capacity(ids.len());
                for id in ids {
                    clean.push(validate_p115_rid(&id)?);
                }
                Some(clean)
            }
            _ => None,
        };
        let (_, driver) = self.resolve_p115_driver(request.account_name.as_deref())?;
        let target_rids = match explicit_rids {
            Some(ids) => ids,
            None => driver
                .rb_list(0, 200)
                .await
                .map_err(map_hexgate_p115_error)?
                .into_iter()
                .map(|item| item.file_id)
                .filter(|id| !id.trim().is_empty())
                .take(200)
                .collect(),
        };
        if target_rids.is_empty() {
            return to_result_value(HostP115CleanRecycleBinResult {
                ok: true,
                cleaned_count: 0,
            });
        }
        driver
            .rb_clean(&password, &target_rids)
            .await
            .map_err(map_hexgate_p115_error)?;
        to_result_value(HostP115CleanRecycleBinResult {
            ok: true,
            cleaned_count: target_rids.len(),
        })
    }

    fn require_hexpool_http(&self) -> Result<&reqwest::Client, PluginRpcError> {
        self.hexpool_http.as_ref().ok_or_else(|| {
            rpc_error(
                "HEXPOOL_UPSTREAM_ERROR",
                "host HexPool HTTP client is unavailable",
            )
        })
    }

    fn resolve_hexpool_endpoint(&self) -> Result<HexPoolProbeEndpoint, PluginRpcError> {
        let hexgate = self.require_hexgate()?;
        let cfg = hexgate.state().config_snapshot();
        let hp = &cfg.hexpool;
        let status = build_hexpool_probe_status(hp);
        if !status.configured || !status.can_lookup {
            return Err(rpc_error(
                "HEXPOOL_NOT_CONFIGURED",
                "HexPool pool URL or node token is not configured or node access is revoked",
            ));
        }
        let base_url = hp.pool_url.trim().trim_end_matches('/').to_owned();
        let token = hp.node_token.trim().to_owned();
        Ok(HexPoolProbeEndpoint {
            base_url,
            token,
            status,
        })
    }

    async fn hexpool_probe_status(&self) -> Result<Value, PluginRpcError> {
        let hexgate = self.hexgate.read().ok().and_then(|guard| guard.clone());
        let Some(hexgate) = hexgate else {
            return to_result_value(HostHexPoolProbeStatusResult {
                available: false,
                configured: false,
                pool_url_masked: None,
                node_id: None,
                node_name: None,
                approval_status: None,
                can_lookup: false,
                can_submit: false,
            });
        };
        let cfg = hexgate.state().config_snapshot();
        to_result_value(build_hexpool_probe_status(&cfg.hexpool))
    }

    async fn hexpool_probe_stats(&self) -> Result<Value, PluginRpcError> {
        let endpoint = self.resolve_hexpool_endpoint()?;
        let result = self
            .hexpool_probe_stats_at(&endpoint.base_url, &endpoint.token)
            .await?;
        to_result_value(result)
    }

    async fn hexpool_probe_stats_at(
        &self,
        base_url: &str,
        token: &str,
    ) -> Result<HostHexPoolProbeStatsResult, PluginRpcError> {
        let client = self.require_hexpool_http()?;
        let url = format!(
            "{}/hexpool/v1/ffprobe/stats",
            base_url.trim_end_matches('/')
        );
        let started = std::time::Instant::now();
        let response = client
            .get(url)
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
            .map_err(|_| {
                rpc_error(
                    "HEXPOOL_UPSTREAM_ERROR",
                    "failed to query HexPool ffprobe stats",
                )
            })?;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let status = response.status();
        if !status.is_success() {
            return Err(map_hexpool_http_error(status));
        }
        let wire: HexPoolWireStatsResponse = response.json().await.map_err(|_| {
            rpc_error(
                "HEXPOOL_UPSTREAM_ERROR",
                "invalid HexPool ffprobe stats response payload",
            )
        })?;
        Ok(HostHexPoolProbeStatsResult {
            total_entries: wire.total_entries,
            verified_entries: wire.verified_entries,
            total_hits: wire.total_hits,
            unique_contributors: wire.unique_contributors,
            updated_at: wire.updated_at,
            latency_ms: Some(latency_ms),
        })
    }

    async fn hexpool_probe_lookup(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostHexPoolProbeLookupRequest = parse_params(params)?;
        let sha1 = normalize_hexpool_sha1(&request.sha1)?;
        if request.file_size.is_some_and(|size| size <= 0) {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "fileSize must be a positive integer",
            ));
        }
        let endpoint = self.resolve_hexpool_endpoint()?;
        let result = self
            .hexpool_probe_lookup_at(
                &endpoint.base_url,
                &endpoint.token,
                &sha1,
                request.file_size,
            )
            .await?;
        to_result_value(result)
    }

    async fn hexpool_probe_lookup_at(
        &self,
        base_url: &str,
        token: &str,
        sha1: &str,
        file_size: Option<i64>,
    ) -> Result<HostHexPoolProbeLookupResult, PluginRpcError> {
        let client = self.require_hexpool_http()?;
        let mut url = format!(
            "{}/hexpool/v1/ffprobe/lookup?sha1={sha1}",
            base_url.trim_end_matches('/')
        );
        if let Some(size) = file_size {
            url.push_str(&format!("&size={size}"));
        }
        let response = client
            .get(url)
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
            .map_err(|_| {
                rpc_error(
                    "HEXPOOL_UPSTREAM_ERROR",
                    "failed to query HexPool ffprobe cache",
                )
            })?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(HostHexPoolProbeLookupResult {
                hit: false,
                media: None,
                file_size: None,
                quality_score: None,
                verified_count: None,
                updated_at: None,
            });
        }
        if !status.is_success() {
            return Err(map_hexpool_http_error(status));
        }
        let mut wire: HexPoolWireLookupResponse = response.json().await.map_err(|_| {
            rpc_error(
                "HEXPOOL_UPSTREAM_ERROR",
                "invalid HexPool ffprobe lookup response payload",
            )
        })?;
        if let Some(media) = wire.media.as_mut() {
            media.thumbnail_jpeg_base64 = None;
        }
        Ok(HostHexPoolProbeLookupResult {
            hit: wire.hit && wire.media.is_some(),
            media: wire.media,
            file_size: wire.file_size,
            quality_score: wire.quality_score,
            verified_count: wire.verified_count,
            updated_at: wire.updated_at,
        })
    }

    async fn hexpool_probe_batch_lookup(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostHexPoolProbeBatchLookupRequest = parse_params(params)?;
        if request.items.is_empty() || request.items.len() > 100 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "items must contain between 1 and 100 entries",
            ));
        }
        let mut wire_items = Vec::with_capacity(request.items.len());
        for item in request.items {
            let sha1 = normalize_hexpool_sha1(&item.sha1)?;
            if item.file_size.is_some_and(|size| size <= 0) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "fileSize must be a positive integer",
                ));
            }
            wire_items.push(HexPoolWireBatchLookupItem {
                sha1,
                file_size: item.file_size,
            });
        }
        let endpoint = self.resolve_hexpool_endpoint()?;
        let result = self
            .hexpool_probe_batch_lookup_at(&endpoint.base_url, &endpoint.token, wire_items)
            .await?;
        to_result_value(result)
    }

    async fn hexpool_probe_batch_lookup_at(
        &self,
        base_url: &str,
        token: &str,
        items: Vec<HexPoolWireBatchLookupItem>,
    ) -> Result<HostHexPoolProbeBatchLookupResult, PluginRpcError> {
        let client = self.require_hexpool_http()?;
        let url = format!(
            "{}/hexpool/v1/ffprobe/batch-lookup",
            base_url.trim_end_matches('/')
        );
        let response = client
            .post(url)
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(5))
            .json(&HexPoolWireBatchLookupRequest { items })
            .send()
            .await
            .map_err(|_| {
                rpc_error(
                    "HEXPOOL_UPSTREAM_ERROR",
                    "failed to query HexPool ffprobe batch cache",
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(map_hexpool_http_error(status));
        }
        let wire: HexPoolWireBatchLookupResponse = response.json().await.map_err(|_| {
            rpc_error(
                "HEXPOOL_UPSTREAM_ERROR",
                "invalid HexPool ffprobe batch-lookup response payload",
            )
        })?;
        let results = wire
            .results
            .into_iter()
            .map(|mut entry| {
                if let Some(media) = entry.media.as_mut() {
                    media.thumbnail_jpeg_base64 = None;
                }
                HostHexPoolProbeBatchLookupEntry {
                    sha1: entry.sha1,
                    hit: entry.hit && entry.media.is_some(),
                    media: entry.media,
                    file_size: entry.file_size,
                    quality_score: entry.quality_score,
                    verified_count: entry.verified_count,
                }
            })
            .collect();
        Ok(HostHexPoolProbeBatchLookupResult { results })
    }

    async fn hexpool_probe_submit(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostHexPoolProbeSubmitRequest = parse_params(params)?;
        if request.items.is_empty() || request.items.len() > 20 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "items must contain between 1 and 20 entries",
            ));
        }
        let mut wire_items = Vec::with_capacity(request.items.len());
        for mut item in request.items {
            let sha1 = normalize_hexpool_sha1(&item.sha1)?;
            if item.file_size <= 0 {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "fileSize must be a positive integer",
                ));
            }
            if item
                .media
                .thumbnail_jpeg_base64
                .as_deref()
                .is_some_and(|thumb| !thumb.trim().is_empty())
            {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "thumbnailJpegBase64 is not allowed in HexPool probe submissions",
                ));
            }
            item.media.thumbnail_jpeg_base64 = None;
            if item.media.streams.is_empty() || item.media.streams.len() > 128 {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "media.streams must contain between 1 and 128 streams",
                ));
            }
            if item.media.duration_ticks.is_none_or(|ticks| ticks <= 0) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "media.durationTicks must be a positive integer",
                ));
            }
            let probed_by = item
                .probed_by
                .as_deref()
                .map(str::trim)
                .filter(|value| {
                    !value.is_empty()
                        && value.chars().count() <= 64
                        && !value.chars().any(char::is_control)
                })
                .map(str::to_owned);
            wire_items.push(HexPoolWireSubmitItem {
                sha1,
                file_size: item.file_size,
                media: item.media,
                probed_by,
            });
        }
        let endpoint = self.resolve_hexpool_endpoint()?;
        if !endpoint.status.can_submit {
            return Err(rpc_error(
                "HEXPOOL_AUTH_ERROR",
                "HexPool node is not approved to submit ffprobe metadata",
            ));
        }
        let result = self
            .hexpool_probe_submit_at(&endpoint.base_url, &endpoint.token, wire_items)
            .await?;
        to_result_value(result)
    }

    async fn hexpool_probe_submit_at(
        &self,
        base_url: &str,
        token: &str,
        items: Vec<HexPoolWireSubmitItem>,
    ) -> Result<HostHexPoolProbeSubmitResult, PluginRpcError> {
        let client = self.require_hexpool_http()?;
        let url = format!(
            "{}/hexpool/v1/ffprobe/submit",
            base_url.trim_end_matches('/')
        );
        let response = client
            .post(url)
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(5))
            .json(&HexPoolWireSubmitRequest {
                schema_version: 1,
                items,
            })
            .send()
            .await
            .map_err(|_| {
                rpc_error(
                    "HEXPOOL_UPSTREAM_ERROR",
                    "failed to submit ffprobe metadata to HexPool",
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(map_hexpool_http_error(status));
        }
        let wire: HexPoolWireSubmitResponse = response.json().await.map_err(|_| {
            rpc_error(
                "HEXPOOL_UPSTREAM_ERROR",
                "invalid HexPool ffprobe submit response payload",
            )
        })?;
        Ok(HostHexPoolProbeSubmitResult {
            accepted: wire.accepted,
            upgraded: wire.upgraded,
            corroborated: wire.corroborated,
            ignored: wire.ignored,
            rejected: wire.rejected,
            details: wire
                .details
                .into_iter()
                .map(|detail| HostHexPoolProbeSubmitDetail {
                    sha1: detail.sha1,
                    status: detail.status,
                    reason: detail.reason,
                })
                .collect(),
        })
    }
}

struct HexPoolProbeEndpoint {
    base_url: String,
    token: String,
    status: HostHexPoolProbeStatusResult,
}

#[derive(serde::Deserialize)]
struct HexPoolWireStatsResponse {
    #[serde(default)]
    total_entries: i64,
    #[serde(default)]
    verified_entries: i64,
    #[serde(default)]
    total_hits: i64,
    #[serde(default)]
    unique_contributors: i64,
    #[serde(default)]
    updated_at: Option<String>,
}

#[derive(serde::Deserialize)]
struct HexPoolWireLookupResponse {
    #[serde(default)]
    hit: bool,
    #[serde(default)]
    file_size: Option<i64>,
    #[serde(default)]
    media: Option<MediaProbeRpcResult>,
    #[serde(default)]
    quality_score: Option<i32>,
    #[serde(default)]
    verified_count: Option<i32>,
    #[serde(default)]
    updated_at: Option<String>,
}

#[derive(serde::Serialize)]
struct HexPoolWireBatchLookupItem {
    sha1: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_size: Option<i64>,
}

#[derive(serde::Serialize)]
struct HexPoolWireBatchLookupRequest {
    items: Vec<HexPoolWireBatchLookupItem>,
}

#[derive(serde::Deserialize)]
struct HexPoolWireBatchLookupEntry {
    sha1: String,
    #[serde(default)]
    hit: bool,
    #[serde(default)]
    file_size: Option<i64>,
    #[serde(default)]
    media: Option<MediaProbeRpcResult>,
    #[serde(default)]
    quality_score: Option<i32>,
    #[serde(default)]
    verified_count: Option<i32>,
}

#[derive(serde::Deserialize)]
struct HexPoolWireBatchLookupResponse {
    #[serde(default)]
    results: Vec<HexPoolWireBatchLookupEntry>,
}

#[derive(serde::Serialize)]
struct HexPoolWireSubmitItem {
    sha1: String,
    file_size: i64,
    media: MediaProbeRpcResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    probed_by: Option<String>,
}

#[derive(serde::Serialize)]
struct HexPoolWireSubmitRequest {
    schema_version: i32,
    items: Vec<HexPoolWireSubmitItem>,
}

#[derive(serde::Deserialize)]
struct HexPoolWireSubmitDetail {
    sha1: String,
    status: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct HexPoolWireSubmitResponse {
    #[serde(default)]
    accepted: i64,
    #[serde(default)]
    upgraded: i64,
    #[serde(default)]
    corroborated: i64,
    #[serde(default)]
    ignored: i64,
    #[serde(default)]
    rejected: i64,
    #[serde(default)]
    details: Vec<HexPoolWireSubmitDetail>,
}

fn build_hexpool_probe_status(hp: &hexgate_core::HexPoolConfig) -> HostHexPoolProbeStatusResult {
    let pool_url = hp.pool_url.trim().trim_end_matches('/');
    let token = hp.node_token.trim();
    let pool_url_masked = mask_hexpool_url(pool_url);
    let configured = !pool_url.is_empty() && !token.is_empty() && pool_url_masked.is_some();
    let approval_trimmed = hp.approval_status.trim();
    let approval_status = (!approval_trimmed.is_empty()).then(|| approval_trimmed.to_owned());
    let revoked_or_rejected = approval_trimmed.eq_ignore_ascii_case("rejected")
        || approval_trimmed.eq_ignore_ascii_case("revoked");
    let can_lookup = configured && !revoked_or_rejected;
    let can_submit = can_lookup
        && (approval_trimmed.is_empty() || approval_trimmed.eq_ignore_ascii_case("approved"));
    let node_id = {
        let trimmed = hp.node_id.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let node_name = {
        let trimmed = hp.node_name.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    HostHexPoolProbeStatusResult {
        available: true,
        configured,
        pool_url_masked,
        node_id,
        node_name,
        approval_status,
        can_lookup,
        can_submit,
    }
}

fn mask_hexpool_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    match parsed.port() {
        Some(port) => Some(format!("{scheme}://{host_part}:{port}")),
        None => Some(format!("{scheme}://{host_part}")),
    }
}

fn normalize_hexpool_sha1(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "sha1 must be a 40-character hexadecimal string",
        ));
    }
    Ok(trimmed.to_ascii_uppercase())
}

fn map_hexpool_http_error(status: reqwest::StatusCode) -> PluginRpcError {
    match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => rpc_error(
            "HEXPOOL_AUTH_ERROR",
            "HexPool rejected node authentication or authorization",
        ),
        reqwest::StatusCode::TOO_MANY_REQUESTS => rpc_error(
            "HEXPOOL_RATE_LIMITED",
            "HexPool ffprobe cache rate limit exceeded",
        ),
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY => {
            rpc_error("INVALID_PARAMS", "HexPool rejected ffprobe request payload")
        }
        other => rpc_error(
            "HEXPOOL_UPSTREAM_ERROR",
            format!("HexPool ffprobe upstream returned HTTP {}", other.as_u16()),
        ),
    }
}

fn map_hexgate_p115_error(error: hexgate_core::HexError) -> PluginRpcError {
    match error {
        hexgate_core::HexError::Auth(_) => rpc_error(
            "P115_AUTH_ERROR",
            "115 account authentication failed or cookie expired",
        ),
        hexgate_core::HexError::RateLimited(_)
        | hexgate_core::HexError::RiskBlocked(_)
        | hexgate_core::HexError::RateLimitCooldown { .. }
        | hexgate_core::HexError::DailyBudgetExceeded { .. } => {
            rpc_error("P115_RISK_LIMITED", error.to_string())
        }
        hexgate_core::HexError::NotFound(_) => rpc_error("P115_NOT_FOUND", error.to_string()),
        hexgate_core::HexError::InvalidInput(_) => rpc_error("INVALID_PARAMS", error.to_string()),
        other => rpc_error("P115_UPSTREAM_ERROR", other.to_string()),
    }
}

fn rel_dir_from_share_path(path: &str) -> String {
    let trimmed = path.trim().trim_start_matches('/');
    match trimmed.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    }
}

fn validate_p115_optional_account_name(
    raw: Option<&str>,
) -> Result<Option<String>, PluginRpcError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > 128 || trimmed.chars().any(char::is_control) {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "accountName must be at most 128 non-control characters",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn verify_existing_strm_ownership(
    canonical_target: &Path,
    meta_len: u64,
    plugin_id: &str,
    denied_message: &str,
) -> Result<(), PluginRpcError> {
    use std::io::Read as _;

    let max_bytes = MAX_PLUGIN_STRM_CONTENT_BYTES as u64 + 16;
    if meta_len > max_bytes {
        return Err(rpc_error(HOST_PERMISSION_DENIED_CODE, denied_message));
    }
    let file = std::fs::File::open(canonical_target)
        .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to read existing .strm file"))?;
    let mut raw = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut raw)
        .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to read existing .strm file"))?;
    if raw.len() as u64 > max_bytes {
        return Err(rpc_error(HOST_PERMISSION_DENIED_CODE, denied_message));
    }
    let existing = String::from_utf8(raw)
        .map_err(|_| rpc_error(HOST_PERMISSION_DENIED_CODE, denied_message))?;
    let first_line = existing
        .lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}').trim())
        .find(|line| !line.is_empty() && !line.starts_with('#'));
    let is_owned = first_line
        .and_then(parse_plugin_strm_target)
        .is_some_and(|(owner, _)| owner == plugin_id);
    if !is_owned {
        return Err(rpc_error(HOST_PERMISSION_DENIED_CODE, denied_message));
    }
    Ok(())
}

fn validate_p115_numeric_id(
    raw: &str,
    field: &str,
    allow_zero: bool,
) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("{field} must be a 1-64 digit numeric 115 ID"),
        ));
    }
    if !allow_zero && trimmed.bytes().all(|byte| byte == b'0') {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("{field} must not target root directory '0'"),
        ));
    }
    if trimmed.len() > 1 && trimmed.starts_with('0') {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("{field} must not contain leading zeros"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_p115_file_ids(ids: &[String], field: &str) -> Result<Vec<String>, PluginRpcError> {
    if ids.is_empty() || ids.len() > 200 {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("{field} must contain between 1 and 200 numeric file IDs"),
        ));
    }
    let mut clean = Vec::with_capacity(ids.len());
    for id in ids {
        clean.push(validate_p115_numeric_id(id, field, false)?);
    }
    Ok(clean)
}

fn validate_p115_share_code(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "shareCode must be 1-64 ASCII alphanumeric characters",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_p115_receive_code(raw: &str, strict_len_4: bool) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let valid_len = if strict_len_4 {
        trimmed.len() == 4
    } else {
        trimmed.len() <= 16
    };
    if !valid_len || !trimmed.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(rpc_error(
            "INVALID_PARAMS",
            if strict_len_4 {
                "receiveCode must be 4 ASCII alphanumeric characters"
            } else {
                "receiveCode must be at most 16 ASCII alphanumeric characters"
            },
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_p115_dir_name(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 128
        || trimmed.chars().any(char::is_control)
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed == "."
        || trimmed == ".."
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "name must be a safe 1-128 character directory name",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_p115_pick_code(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "pickCode must be 1-64 ASCII alphanumeric characters",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_p115_user_agent(raw: Option<&str>) -> Result<String, PluginRpcError> {
    let Some(raw) = raw else {
        return Ok("Mozilla/5.0".to_owned());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok("Mozilla/5.0".to_owned());
    }
    if trimmed.len() > 512 || trimmed.chars().any(char::is_control) {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "userAgent must be at most 512 non-control bytes",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_p115_rid(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "rids must contain valid 1-64 character recycle bin IDs",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_host_identifier(
    raw: &str,
    field: &str,
    max_chars: usize,
) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > max_chars
        || trimmed.chars().any(char::is_control)
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("{field} must be 1-{max_chars} non-control characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_http_url(raw: &str, field: &str) -> Result<Option<String>, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 1024
        || trimmed.chars().any(char::is_control)
        || !(trimmed.starts_with("http://") || trimmed.starts_with("https://"))
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("{field} must be a valid http:// or https:// URL"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_plugin_scan_relative_path(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 512
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "relative path must be a clean relative path without control characters",
        ));
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(rpc_error(
                "HOST_UNSAFE_PATH",
                "relative path contains empty or traversal segments",
            ));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

fn validate_plugin_strm_relative_path(raw: &str) -> Result<(String, Vec<String>), PluginRpcError> {
    let clean = validate_plugin_scan_relative_path(raw)?;
    let path = Path::new(&clean);
    let is_strm = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
    let has_stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| !stem.trim().is_empty() && !stem.starts_with('.'));
    if !is_strm || !has_stem {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "relativePath must end with a valid .strm filename",
        ));
    }
    let parts = clean.split('/').map(str::to_owned).collect();
    Ok((clean, parts))
}

fn validate_plugin_owned_strm_content(
    plugin_id: &str,
    content: &str,
) -> Result<String, PluginRpcError> {
    let trimmed = content.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_PLUGIN_STRM_CONTENT_BYTES
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('\0')
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!(
                "strm content must be a single line within {MAX_PLUGIN_STRM_CONTENT_BYTES} bytes"
            ),
        ));
    }
    let Some((owner_plugin_id, _)) = parse_plugin_strm_target(trimmed) else {
        return Err(rpc_error(
            HOST_PERMISSION_DENIED_CODE,
            "strm content must use lux-plugin://<plugin_id>/<opaque> targeting the calling plugin",
        ));
    };
    if owner_plugin_id != plugin_id {
        return Err(rpc_error(
            HOST_PERMISSION_DENIED_CODE,
            "strm content must target the calling plugin's own lux-plugin://<plugin_id>/ namespace",
        ));
    }
    Ok(trimmed.to_owned())
}

impl HostRpcHandler for PluginHostApiHandler {
    fn handle<'a>(
        &'a self,
        plugin_id: &'a str,
        method: &'a str,
        params: Value,
    ) -> HostRpcFuture<'a> {
        Box::pin(async move { self.dispatch(plugin_id, method, params).await })
    }

    fn granted_permissions<'a>(&'a self, plugin_id: &'a str) -> HostPermissionsFuture<'a> {
        Box::pin(async move { self.effective_permissions(plugin_id).await })
    }
}

fn project_host_item(item: StoredPluginHostItem) -> HostItemSummary {
    let provider_ids = item
        .provider_ids_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(raw).ok())
        .unwrap_or_default();
    HostItemSummary {
        id: item.id,
        library_id: item.library_id,
        item_type: item.item_type,
        title: item.title,
        original_title: item.original_title,
        production_year: item.production_year,
        parent_id: item.parent_id,
        series_id: item.series_id,
        season_number: item.season_number,
        episode_number: item.episode_number,
        runtime_ticks: item.runtime_ticks,
        rating: item.rating,
        provider_ids,
        added_at: item.added_at,
    }
}

fn validate_kv_key(key: &str) -> Result<(), PluginRpcError> {
    if key.is_empty()
        || key.chars().count() > MAX_PLUGIN_KV_KEY_CHARS
        || key.chars().any(char::is_control)
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("KV key must be 1..={MAX_PLUGIN_KV_KEY_CHARS} non-control characters"),
        ));
    }
    Ok(())
}

fn validate_id<'a>(field: &str, value: &'a str) -> Result<&'a str, PluginRpcError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(rpc_error("INVALID_PARAMS", format!("invalid {field}")));
    }
    Ok(trimmed)
}

fn normalize_subtitle_language(language: &str) -> Result<String, PluginRpcError> {
    let trimmed = language.trim();
    if trimmed.is_empty()
        || trimmed.len() > 16
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "subtitle language must be 1..=16 ASCII alphanumeric, '-', or '_' characters",
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn normalize_subtitle_format(format: &str) -> Result<String, PluginRpcError> {
    let normalized = format.trim().trim_start_matches('.').to_ascii_lowercase();
    if !ALLOWED_SUBTITLE_FORMATS.contains(&normalized.as_str()) {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!(
                "unsupported subtitle format '{format}' (allowed: {})",
                ALLOWED_SUBTITLE_FORMATS.join(", ")
            ),
        ));
    }
    Ok(normalized)
}

fn subtitle_codec_for_format(format: &str) -> &'static str {
    match format {
        "srt" => "subrip",
        "ass" => "ass",
        "ssa" => "ssa",
        "vtt" => "webvtt",
        _ => "subrip",
    }
}

fn normalize_chapter_marker_type(marker_type: &str) -> Result<&'static str, PluginRpcError> {
    match marker_type.trim() {
        "IntroStart" | "INTRO_START" => Ok("INTRO_START"),
        "IntroEnd" | "INTRO_END" => Ok("INTRO_END"),
        "CreditsStart" | "CREDITS_START" => Ok("CREDITS_START"),
        other => Err(rpc_error(
            "INVALID_PARAMS",
            format!(
                "unsupported chapter markerType '{other}' (allowed: IntroStart, IntroEnd, CreditsStart)"
            ),
        )),
    }
}

async fn resolve_safe_media_root_and_parent(
    root_path: &str,
    relative_path: &str,
) -> Result<(PathBuf, PathBuf, String), PluginRpcError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "media source path escapes library root",
        ));
    }
    let stem = relative
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "media filename has no stem"))?
        .to_owned();
    let root = fs::canonicalize(root_path)
        .await
        .map_err(|_| rpc_error("HOST_NOT_FOUND", "library root is unavailable"))?;
    let media_path = fs::canonicalize(root.join(relative))
        .await
        .map_err(|_| rpc_error("HOST_NOT_FOUND", "media file is unavailable on disk"))?;
    if !media_path.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &media_path)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "media path resolves outside library root",
        ));
    }
    let parent = media_path
        .parent()
        .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "media file has no parent directory"))?
        .to_path_buf();
    if !parent.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &parent)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "media parent directory escapes library root",
        ));
    }
    Ok((root, parent, stem))
}

async fn resolve_safe_subtitle_sidecar_path(
    root_path: &str,
    relative_path: &str,
    language: &str,
    format: &str,
    forced: bool,
) -> Result<(PathBuf, String), PluginRpcError> {
    let (root, parent, stem) = resolve_safe_media_root_and_parent(root_path, relative_path).await?;
    let file_name = if forced {
        format!("{stem}.{language}.forced.{format}")
    } else {
        format!("{stem}.{language}.{format}")
    };
    let sidecar_abs = parent.join(&file_name);
    if let Ok(canonical_sidecar) = fs::canonicalize(&sidecar_abs).await
        && !canonical_sidecar.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &canonical_sidecar)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "subtitle target resolves outside library root",
        ));
    }
    let mut rel_path = PathBuf::from(relative_path);
    rel_path.set_file_name(&file_name);
    let sidecar_rel = rel_path.to_string_lossy().replace('\\', "/");
    Ok((sidecar_abs, sidecar_rel))
}

async fn resolve_safe_danmaku_sidecar_path(
    root_path: &str,
    relative_path: &str,
) -> Result<(PathBuf, String), PluginRpcError> {
    let (root, parent, _) = resolve_safe_media_root_and_parent(root_path, relative_path).await?;
    let sidecar_rel_path = danmaku_sidecar_path(Path::new(relative_path))
        .map_err(|_| rpc_error("HOST_UNSAFE_PATH", "danmaku sidecar path is invalid"))?;
    let file_name = sidecar_rel_path
        .file_name()
        .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "danmaku sidecar filename is invalid"))?;
    let sidecar_abs = parent.join(file_name);
    if let Ok(canonical_sidecar) = fs::canonicalize(&sidecar_abs).await
        && !canonical_sidecar.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &canonical_sidecar)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "danmaku target resolves outside library root",
        ));
    }
    let sidecar_rel = sidecar_rel_path.to_string_lossy().replace('\\', "/");
    Ok((sidecar_abs, sidecar_rel))
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, PluginRpcError> {
    serde_json::from_value(params).map_err(|error| rpc_error("INVALID_PARAMS", error.to_string()))
}

fn to_result_value<T: serde::Serialize>(value: T) -> Result<Value, PluginRpcError> {
    serde_json::to_value(value).map_err(|error| rpc_error("HOST_INTERNAL", error.to_string()))
}

fn rpc_error(code: impl Into<String>, message: impl Into<String>) -> PluginRpcError {
    PluginRpcError {
        code: code.into(),
        message: message.into(),
    }
}

pub(crate) struct SubtitleSidecarWriteInput<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) media_source_id: Option<&'a str>,
    pub(crate) language: &'a str,
    pub(crate) format: &'a str,
    pub(crate) content: &'a str,
    pub(crate) title: Option<&'a str>,
    pub(crate) is_default: bool,
    pub(crate) is_forced: bool,
    pub(crate) overwrite: bool,
}

#[derive(Debug)]
pub(crate) enum SubtitleSidecarWriteError {
    InvalidParams(String),
    NotFound(&'static str),
    Conflict(&'static str),
    UnsafePath(String),
    Io(String),
    Storage(&'static str),
}

impl SubtitleSidecarWriteError {
    pub(crate) fn into_rpc_error(self) -> PluginRpcError {
        match self {
            Self::InvalidParams(message) => rpc_error("INVALID_PARAMS", message),
            Self::NotFound(message) => rpc_error("HOST_NOT_FOUND", message),
            Self::Conflict(message) => rpc_error("HOST_CONFLICT", message),
            Self::UnsafePath(message) => rpc_error("HOST_UNSAFE_PATH", message),
            Self::Io(message) => rpc_error("HOST_IO_ERROR", message),
            Self::Storage(message) => rpc_error("HOST_STORAGE_ERROR", message),
        }
    }
}

pub(crate) async fn write_item_subtitle_sidecar(
    database: &Database,
    metadata_dir: Option<&Path>,
    input: SubtitleSidecarWriteInput<'_>,
) -> Result<HostSidecarWriteSubtitleResult, SubtitleSidecarWriteError> {
    let item_id = validate_id("itemId", input.item_id)
        .map_err(|err| SubtitleSidecarWriteError::InvalidParams(err.message))?;
    let language = normalize_subtitle_language(input.language)
        .map_err(|err| SubtitleSidecarWriteError::InvalidParams(err.message))?;
    let format = normalize_subtitle_format(input.format)
        .map_err(|err| SubtitleSidecarWriteError::InvalidParams(err.message))?;
    if input.content.is_empty()
        || input.content.len() > MAX_SUBTITLE_BYTES
        || input.content.as_bytes().contains(&0)
    {
        return Err(SubtitleSidecarWriteError::InvalidParams(format!(
            "subtitle content must be non-empty UTF-8 within {MAX_SUBTITLE_BYTES} bytes"
        )));
    }
    let title = input
        .title
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if value.chars().count() > 128 || value.chars().any(char::is_control) {
                Err(SubtitleSidecarWriteError::InvalidParams(
                    "subtitle title is invalid".to_owned(),
                ))
            } else {
                Ok(value.to_owned())
            }
        })
        .transpose()?;

    let source = database
        .plugin_host_media_source_for_item(item_id, input.media_source_id)
        .await
        .map_err(|_| SubtitleSidecarWriteError::Storage("failed to resolve media source"))?
        .ok_or(SubtitleSidecarWriteError::NotFound(
            "media item has no writable media source",
        ))?;

    let write_target =
        crate::application::metadata_writeback::item_metadata_write_target(database, item_id)
            .await
            .map_err(|_| {
                SubtitleSidecarWriteError::Storage("failed to resolve metadata write target")
            })?;

    let (sidecar_abs, sidecar_rel, mirror_path) = if write_target.is_metadata_only() {
        resolve_safe_media_root_and_parent(&source.root_path, &source.relative_path)
            .await
            .map_err(|err| match err.code.as_str() {
                "HOST_IO_ERROR" => SubtitleSidecarWriteError::Io(err.message),
                "INVALID_PARAMS" => SubtitleSidecarWriteError::InvalidParams(err.message),
                _ => SubtitleSidecarWriteError::UnsafePath(err.message),
            })?;
        let metadata_root = metadata_dir.ok_or_else(|| {
            SubtitleSidecarWriteError::Io("metadata directory is not configured".to_owned())
        })?;
        let (abs, logical) = crate::application::metadata_paths::metadata_managed_subtitle_path(
            metadata_root,
            item_id,
            &source.source_id,
            &language,
            &format,
            input.is_forced,
        )
        .map_err(|_| {
            SubtitleSidecarWriteError::UnsafePath("subtitle metadata path is invalid".to_owned())
        })?;
        crate::application::metadata_paths::ensure_safe_metadata_write_target(metadata_root, &abs)
            .await
            .map_err(|_| {
                SubtitleSidecarWriteError::Io("failed to prepare subtitle metadata path".to_owned())
            })?;
        (abs, logical, None)
    } else {
        let (abs, rel) = resolve_safe_subtitle_sidecar_path(
            &source.root_path,
            &source.relative_path,
            &language,
            &format,
            input.is_forced,
        )
        .await
        .map_err(|err| match err.code.as_str() {
            "HOST_IO_ERROR" => SubtitleSidecarWriteError::Io(err.message),
            "INVALID_PARAMS" => SubtitleSidecarWriteError::InvalidParams(err.message),
            _ => SubtitleSidecarWriteError::UnsafePath(err.message),
        })?;
        let mirror = if write_target.mirrors_to_metadata_dir() {
            metadata_dir.and_then(|root| {
                crate::application::metadata_paths::metadata_managed_subtitle_path(
                    root,
                    item_id,
                    &source.source_id,
                    &language,
                    &format,
                    input.is_forced,
                )
                .ok()
                .map(|(mirror_abs, _)| (root.to_path_buf(), mirror_abs))
            })
        } else {
            None
        };
        (abs, rel, mirror)
    };

    let bytes = input.content.as_bytes();
    write_file_atomically(
        &sidecar_abs,
        bytes,
        AtomicWriteOptions {
            temp_suffix: "subtitle.tmp",
            reject_symlink_target: true,
            overwrite: input.overwrite,
            private_mode_0600: false,
            require_parent_and_name: true,
        },
    )
    .await
    .map_err(|error| match error {
        AtomicWriteError::AlreadyExists(_) => SubtitleSidecarWriteError::Conflict(
            "subtitle sidecar already exists (set overwrite=true to replace)",
        ),
        AtomicWriteError::SymlinkTarget(_) => {
            SubtitleSidecarWriteError::UnsafePath("subtitle target cannot be a symlink".to_owned())
        }
        AtomicWriteError::InvalidPath(_) => {
            SubtitleSidecarWriteError::UnsafePath("subtitle sidecar path is invalid".to_owned())
        }
        AtomicWriteError::Io { .. } => {
            SubtitleSidecarWriteError::Io("failed to write subtitle sidecar".to_owned())
        }
    })?;
    if let Some((metadata_root, mirror_abs)) = mirror_path
        && crate::application::metadata_paths::ensure_safe_metadata_write_target(
            &metadata_root,
            &mirror_abs,
        )
        .await
        .is_ok()
    {
        let _ = write_file_atomically(
            &mirror_abs,
            bytes,
            AtomicWriteOptions {
                temp_suffix: "subtitle.tmp",
                reject_symlink_target: true,
                overwrite: true,
                private_mode_0600: false,
                require_parent_and_name: true,
            },
        )
        .await;
    }

    let codec = subtitle_codec_for_format(&format);
    let stream_index = database
        .plugin_host_upsert_external_subtitle(
            &source.source_id,
            &sidecar_rel,
            codec,
            Some(&language),
            title.as_deref(),
            input.is_default,
            input.is_forced,
        )
        .await
        .map_err(|_| SubtitleSidecarWriteError::Storage("failed to index subtitle sidecar"))?;

    Ok(HostSidecarWriteSubtitleResult {
        ok: true,
        item_id: item_id.to_owned(),
        media_source_id: source.source_id,
        language,
        format,
        bytes: bytes.len(),
        stream_index,
    })
}

/// Recursively strips sensitive keys before dispatching host events to external plugins.
pub(crate) fn sanitize_event_payload(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sanitized = serde_json::Map::with_capacity(map.len());
            for (key, entry) in map {
                if is_sensitive_event_key(&key) {
                    continue;
                }
                sanitized.insert(key, sanitize_event_payload(entry));
            }
            Value::Object(sanitized)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(sanitize_event_payload).collect())
        }
        other => other,
    }
}

fn is_sensitive_event_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "path"
            | "filepath"
            | "file_path"
            | "source_path"
            | "sourcepath"
            | "directurl"
            | "direct_url"
            | "streamurl"
            | "stream_url"
            | "token"
            | "accesstoken"
            | "access_token"
            | "secret"
            | "password"
            | "email"
    )
}

#[cfg(test)]
mod strm_and_metadata_host_api_tests {
    use super::*;
    use crate::{
        application::{
            libraries::LibraryService,
            plugin_protocol::{
                HOST_API_METADATA_READ, HOST_API_STRM_WRITE, MAX_PLUGIN_STRM_SCAN_PATHS,
            },
            plugins::PluginRuntimeCache,
        },
        config::Config,
        library::LibraryKind,
    };
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use tempfile::tempdir;

    #[derive(Default)]
    struct RecordedScanCall {
        library_id: Option<LibraryId>,
        #[allow(dead_code)]
        root_id: String,
        upsert_paths: Vec<String>,
        deleted_paths: Vec<String>,
    }

    #[derive(Default)]
    struct MockScanTrigger {
        calls: StdMutex<Vec<RecordedScanCall>>,
    }

    impl HostStrmScanTrigger for MockScanTrigger {
        fn enqueue_incremental_strm_scan<'a>(
            &'a self,
            library_id: LibraryId,
            root_id: String,
            upsert_paths: Vec<String>,
            deleted_paths: Vec<String>,
        ) -> HostStrmScanFuture<'a> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(RecordedScanCall {
                        library_id: Some(library_id),
                        root_id,
                        upsert_paths,
                        deleted_paths,
                    });
                Ok(Some("scan-job-1".to_owned()))
            })
        }
    }

    #[derive(Default)]
    struct MockMetadataSearcher {
        last_request: StdMutex<Option<HostMetadataSearchRequest>>,
    }

    impl HostMetadataSearcher for MockMetadataSearcher {
        fn search_metadata<'a>(
            &'a self,
            request: HostMetadataSearchRequest,
        ) -> HostMetadataSearchFuture<'a> {
            Box::pin(async move {
                *self.last_request.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(request.clone());
                Ok(HostMetadataSearchResult {
                    provider_key: "tmdb".to_owned(),
                    items: vec![HostMetadataSearchItem {
                        provider_id: "438631".to_owned(),
                        title: "Dune".to_owned(),
                        original_title: Some("Dune".to_owned()),
                        year: Some(2021),
                        overview: Some("A mythic hero's journey.".to_owned()),
                        poster_url: Some("https://image.tmdb.org/t/p/w500/dune.jpg".to_owned()),
                        item_type: request.item_type,
                    }],
                })
            })
        }
    }

    async fn setup_host_api_fixture(
        plugin_id: &str,
        declared_host_api: &[&str],
        granted_host_api: &[&str],
    ) -> Result<
        (
            tempfile::TempDir,
            PathBuf,
            LibraryId,
            PluginHostApiHandler,
            Arc<MockScanTrigger>,
            Arc<MockMetadataSearcher>,
        ),
        Box<dyn std::error::Error>,
    > {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let media_root = root.path().join("media");
        tokio::fs::create_dir_all(&media_root).await?;
        let plugin_dir = config_dir.join("plugins").join(plugin_id);
        tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
        tokio::fs::write(plugin_dir.join("binaries/plugin"), "#!/bin/sh\n").await?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": plugin_id,
                "name": "STRM Author Test",
                "version": "1.0.0",
                "apiVersion": 3,
                "runtime": { "kind": "process", "entrypoint": "binaries/plugin", "transport": "uds-http" },
                "type": "general",
                "category": "INTEGRATION",
                "capabilities": ["strm.resolve", "ui.panel"],
                "uiPanel": { "title": "STRM Workbench", "entryPath": "/" },
                "permissions": {
                    "network": [],
                    "hostApi": declared_host_api
                },
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Virtual Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(library.id, &media_root.to_string_lossy())
            .await?;

        database
            .install_plugin_with_enabled(plugin_id, true)
            .await?;
        if !granted_host_api.is_empty() {
            let grants: Vec<String> = granted_host_api.iter().map(|s| (*s).to_owned()).collect();
            database
                .set_plugin_enabled_with_grants(plugin_id, true, Some(&grants))
                .await?;
        }

        let catalog = Arc::new(RwLock::new(Arc::new(PluginCatalog::discover(
            &config_dir.join("plugins"),
        ))));
        let handler = PluginHostApiHandler::new(
            database,
            catalog,
            Arc::new(PluginTaskTracker::default()),
            Arc::new(RwLock::new(PluginRuntimeCache::default())),
        );
        let scan_trigger = Arc::new(MockScanTrigger::default());
        let metadata_searcher = Arc::new(MockMetadataSearcher::default());
        handler.set_strm_scan_trigger(Some(scan_trigger.clone()));
        handler.set_metadata_searcher(Some(metadata_searcher.clone()));

        Ok((
            root,
            media_root,
            library.id,
            handler,
            scan_trigger,
            metadata_searcher,
        ))
    }

    #[tokio::test]
    async fn host_strm_upsert_delete_scan_and_metadata_enforce_ownership_and_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugin_id = "org.example.strm-author";
        let (_tmp, media_root, library_id, handler, scan_trigger, metadata_searcher) =
            setup_host_api_fixture(
                plugin_id,
                &[HOST_API_STRM_WRITE, HOST_API_METADATA_READ],
                &[HOST_API_STRM_WRITE, HOST_API_METADATA_READ],
            )
            .await?;

        // 1. Upsert creates nested directories and writes plugin-owned .strm atomically.
        let created: HostStrmUpsertResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_UPSERT_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm",
                        "content": "lux-plugin://org.example.strm-author/item-1",
                        "overwrite": false
                    }),
                )
                .await
                .expect("upsert should succeed"),
        )?;
        assert!(created.ok);
        assert!(created.created);
        assert_eq!(created.relative_path, "Dune (2021)/Dune (2021).strm");
        let strm_path = media_root.join("Dune (2021)/Dune (2021).strm");
        assert_eq!(
            tokio::fs::read_to_string(&strm_path).await?,
            "lux-plugin://org.example.strm-author/item-1\n"
        );

        // 2. overwrite=false rejects existing file with HOST_CONFLICT.
        let conflict = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Dune (2021)/Dune (2021).strm",
                    "content": "lux-plugin://org.example.strm-author/item-2",
                    "overwrite": false
                }),
            )
            .await
            .expect_err("overwrite=false must reject");
        assert_eq!(conflict.code, "HOST_CONFLICT");

        // 3. overwrite=true updates content.
        let updated: HostStrmUpsertResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_UPSERT_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm",
                        "content": "lux-plugin://org.example.strm-author/item-2",
                        "overwrite": true
                    }),
                )
                .await
                .expect("overwrite=true should succeed"),
        )?;
        assert!(!updated.created);
        assert_eq!(
            tokio::fs::read_to_string(&strm_path).await?,
            "lux-plugin://org.example.strm-author/item-2\n"
        );

        // 4. Rejects cross-plugin namespace, plain HTTP target, path traversal, and non-.strm files.
        let wrong_owner = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Other/Other.strm",
                    "content": "lux-plugin://org.example.other/item-1"
                }),
            )
            .await
            .expect_err("cross-plugin namespace must be rejected");
        assert_eq!(wrong_owner.code, HOST_PERMISSION_DENIED_CODE);

        let plain_http = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Other/Http.strm",
                    "content": "https://cdn.example.com/movie.mp4"
                }),
            )
            .await
            .expect_err("plain HTTP URL must be rejected");
        assert_eq!(plain_http.code, HOST_PERMISSION_DENIED_CODE);

        let traversal = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "../escape.strm",
                    "content": "lux-plugin://org.example.strm-author/item-1"
                }),
            )
            .await
            .expect_err("path traversal must be rejected");
        assert_eq!(traversal.code, "HOST_UNSAFE_PATH");

        let non_strm = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Dune (2021)/evil.sh",
                    "content": "lux-plugin://org.example.strm-author/item-1"
                }),
            )
            .await
            .expect_err("non-.strm extension must be rejected");
        assert_eq!(non_strm.code, "INVALID_PARAMS");

        // 5. Overwrite=true and delete both refuse non-owned .strm files and leave them intact.
        let foreign_path = media_root.join("Foreign.strm");
        tokio::fs::write(&foreign_path, "https://cdn.example.com/foreign.mp4\n").await?;
        let foreign_overwrite = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Foreign.strm",
                    "content": "lux-plugin://org.example.strm-author/hijack",
                    "overwrite": true
                }),
            )
            .await
            .expect_err("overwriting user-authored .strm must be denied");
        assert_eq!(foreign_overwrite.code, HOST_PERMISSION_DENIED_CODE);
        assert_eq!(
            tokio::fs::read_to_string(&foreign_path).await?,
            "https://cdn.example.com/foreign.mp4\n"
        );

        let other_plugin_path = media_root.join("OtherPlugin.strm");
        tokio::fs::write(
            &other_plugin_path,
            "lux-plugin://org.example.other-author/item-9\n",
        )
        .await?;
        let other_plugin_overwrite = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "OtherPlugin.strm",
                    "content": "lux-plugin://org.example.strm-author/hijack",
                    "overwrite": true
                }),
            )
            .await
            .expect_err("overwriting another plugin's .strm must be denied");
        assert_eq!(other_plugin_overwrite.code, HOST_PERMISSION_DENIED_CODE);
        assert_eq!(
            tokio::fs::read_to_string(&other_plugin_path).await?,
            "lux-plugin://org.example.other-author/item-9\n"
        );

        let foreign_del = handler
            .dispatch(
                plugin_id,
                HOST_STRM_DELETE_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Foreign.strm"
                }),
            )
            .await
            .expect_err("foreign .strm deletion must be denied");
        assert_eq!(foreign_del.code, HOST_PERMISSION_DENIED_CODE);
        assert!(foreign_path.is_file());

        // 6. Delete removes owned .strm and prunes empty parent directory without removing root.
        let deleted: HostStrmDeleteResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_DELETE_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm"
                    }),
                )
                .await
                .expect("owned .strm delete should succeed"),
        )?;
        assert!(deleted.ok);
        assert!(deleted.deleted);
        assert!(!strm_path.exists());
        assert!(!media_root.join("Dune (2021)").exists());
        assert!(media_root.is_dir());

        // Deleting a non-existent file is idempotent.
        let deleted_again: HostStrmDeleteResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_DELETE_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm"
                    }),
                )
                .await
                .expect("idempotent delete should succeed"),
        )?;
        assert!(deleted_again.ok);
        assert!(!deleted_again.deleted);

        // 7. host.strm.triggerScan validates bounds and delegates to incremental scan trigger.
        let empty_scan = handler
            .dispatch(
                plugin_id,
                HOST_STRM_TRIGGER_SCAN_METHOD,
                json!({ "libraryId": library_id.to_string(), "paths": [], "deletedPaths": [] }),
            )
            .await
            .expect_err("empty scan paths must fail");
        assert_eq!(empty_scan.code, "INVALID_PARAMS");

        let too_many: Vec<String> = (0..=MAX_PLUGIN_STRM_SCAN_PATHS)
            .map(|i| format!("Movie-{i}.strm"))
            .collect();
        let over_limit = handler
            .dispatch(
                plugin_id,
                HOST_STRM_TRIGGER_SCAN_METHOD,
                json!({ "libraryId": library_id.to_string(), "paths": too_many }),
            )
            .await
            .expect_err("over-limit scan paths must fail");
        assert_eq!(over_limit.code, "INVALID_PARAMS");

        let scan_res: HostStrmTriggerScanResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_TRIGGER_SCAN_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "paths": ["Dune (2021)/Dune (2021).strm", "Dune (2021)/Dune (2021).strm"],
                        "deletedPaths": ["Old/Old.strm"]
                    }),
                )
                .await
                .expect("valid scan trigger should succeed"),
        )?;
        assert!(scan_res.ok);
        assert_eq!(scan_res.queued_paths, 2);
        assert_eq!(scan_res.job_id.as_deref(), Some("scan-job-1"));
        {
            let calls = scan_trigger.calls.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].library_id, Some(library_id));
            assert_eq!(calls[0].upsert_paths, vec!["Dune (2021)/Dune (2021).strm"]);
            assert_eq!(calls[0].deleted_paths, vec!["Old/Old.strm"]);
        }

        // 8. host.metadata.search validates params and returns sanitized matches.
        let bad_type = handler
            .dispatch(
                plugin_id,
                HOST_METADATA_SEARCH_METHOD,
                json!({ "query": "Dune", "itemType": "ALBUM" }),
            )
            .await
            .expect_err("invalid itemType must fail");
        assert_eq!(bad_type.code, "INVALID_PARAMS");

        let search_res: HostMetadataSearchResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_METADATA_SEARCH_METHOD,
                    json!({ "query": " Dune ", "itemType": "movie", "year": 2021, "limit": 99 }),
                )
                .await
                .expect("metadata search should succeed"),
        )?;
        assert_eq!(search_res.provider_key, "tmdb");
        assert_eq!(search_res.items.len(), 1);
        assert_eq!(search_res.items[0].provider_id, "438631");
        let last_req = metadata_searcher
            .last_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("search request captured");
        assert_eq!(last_req.query, "Dune");
        assert_eq!(last_req.item_type, "MOVIE");
        assert_eq!(last_req.limit, Some(25));

        Ok(())
    }

    #[tokio::test]
    async fn host_strm_and_metadata_require_granted_permissions()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugin_id = "org.example.ungranted";
        let (_tmp, _media_root, library_id, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[HOST_API_STRM_WRITE, HOST_API_METADATA_READ],
            &[],
        )
        .await?;

        let strm_err = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Dune.strm",
                    "content": "lux-plugin://org.example.ungranted/1"
                }),
            )
            .await
            .expect_err("ungranted strm.write must fail");
        assert_eq!(strm_err.code, HOST_PERMISSION_DENIED_CODE);

        let meta_err = handler
            .dispatch(
                plugin_id,
                HOST_METADATA_SEARCH_METHOD,
                json!({ "query": "Dune", "itemType": "MOVIE" }),
            )
            .await
            .expect_err("ungranted metadata.read must fail");
        assert_eq!(meta_err.code, HOST_PERMISSION_DENIED_CODE);

        Ok(())
    }

    #[tokio::test]
    async fn host_users_notifications_and_runtime_rpc_enforce_permissions_and_admin_guard()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::plugin_protocol::{
            HOST_API_NOTIFICATIONS_SEND, HOST_API_RUNTIME_PUBLIC_URL, HOST_API_USERS_LIFECYCLE,
            HOST_API_USERS_READ,
        };

        struct MockUserLifecycle {
            users: StdMutex<Vec<HostUserRecord>>,
        }

        impl HostUserLifecycleBridge for MockUserLifecycle {
            fn get_user<'a>(&'a self, user_id: String) -> HostUserLookupFuture<'a> {
                Box::pin(async move {
                    Ok(self
                        .users
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .find(|u| u.id == user_id)
                        .cloned())
                })
            }

            fn resolve_by_username<'a>(&'a self, username: String) -> HostUserLookupFuture<'a> {
                Box::pin(async move {
                    Ok(self
                        .users
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .find(|u| u.username.eq_ignore_ascii_case(&username))
                        .cloned())
                })
            }

            fn list_users<'a>(&'a self, request: HostUsersListRequest) -> HostUserListFuture<'a> {
                Box::pin(async move {
                    let guard = self.users.lock().unwrap_or_else(|e| e.into_inner());
                    let filtered: Vec<HostUserRecord> = guard
                        .iter()
                        .filter(|u| match request.search.as_deref() {
                            Some(q) => u.username.contains(q) || u.display_name.contains(q),
                            None => true,
                        })
                        .cloned()
                        .collect();
                    let total = filtered.len() as u64;
                    let limit = request.limit.unwrap_or(50);
                    Ok(HostUsersListResult {
                        users: filtered
                            .into_iter()
                            .skip(request.offset as usize)
                            .take(limit as usize)
                            .collect(),
                        total,
                        offset: request.offset,
                        limit,
                    })
                })
            }

            fn create_user<'a>(
                &'a self,
                _plugin_id: String,
                request: HostUsersCreateRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async move {
                    let record = HostUserRecord {
                        id: format!("u-{}", request.username),
                        username: request.username.clone(),
                        display_name: request.display_name.unwrap_or(request.username),
                        role: "USER".to_owned(),
                        is_admin: false,
                        is_disabled: false,
                        expires_at: request.expires_at,
                        group_id: request.group_id,
                        ..Default::default()
                    };
                    self.users
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(record.clone());
                    Ok(record)
                })
            }

            fn set_expiration<'a>(
                &'a self,
                _plugin_id: String,
                request: HostUsersSetExpirationRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async move {
                    let mut guard = self.users.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(user) = guard.iter_mut().find(|u| u.id == request.user_id) else {
                        return Err(rpc_error("USER_NOT_FOUND", "user not found"));
                    };
                    if user.is_admin {
                        return Err(rpc_error(
                            HOST_PERMISSION_DENIED_CODE,
                            "plugins cannot mutate administrator accounts",
                        ));
                    }
                    user.expires_at = request.expires_at;
                    Ok(user.clone())
                })
            }

            fn set_ban_state<'a>(
                &'a self,
                _plugin_id: String,
                request: HostUsersSetBanStateRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async move {
                    let mut guard = self.users.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(user) = guard.iter_mut().find(|u| u.id == request.user_id) else {
                        return Err(rpc_error("USER_NOT_FOUND", "user not found"));
                    };
                    if user.is_admin {
                        return Err(rpc_error(
                            HOST_PERMISSION_DENIED_CODE,
                            "plugins cannot mutate administrator accounts",
                        ));
                    }
                    user.is_disabled = request.disabled;
                    user.disabled_reason = request.reason;
                    user.disabled_message = request.message;
                    Ok(user.clone())
                })
            }

            fn set_group<'a>(
                &'a self,
                _plugin_id: String,
                request: HostUsersSetGroupRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async move {
                    let mut guard = self.users.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(user) = guard.iter_mut().find(|u| u.id == request.user_id) else {
                        return Err(rpc_error("USER_NOT_FOUND", "user not found"));
                    };
                    if user.is_admin {
                        return Err(rpc_error(
                            HOST_PERMISSION_DENIED_CODE,
                            "plugins cannot mutate administrator accounts",
                        ));
                    }
                    user.group_id = request.group_id;
                    Ok(user.clone())
                })
            }
        }

        struct MockNotifications {
            sent: StdMutex<Vec<(String, HostNotificationsSendRequest)>>,
        }

        impl HostNotificationDispatcher for MockNotifications {
            fn send_notification<'a>(
                &'a self,
                plugin_id: String,
                request: HostNotificationsSendRequest,
            ) -> HostNotificationSendFuture<'a> {
                Box::pin(async move {
                    self.sent
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((plugin_id, request));
                    Ok(HostNotificationsSendResult {
                        dispatched: true,
                        event_id: Some("evt-1".to_owned()),
                    })
                })
            }
        }

        struct MockRuntimeReader(Option<String>);

        impl HostRuntimeConfigReader for MockRuntimeReader {
            fn public_base_url<'a>(&'a self) -> HostPublicBaseUrlFuture<'a> {
                Box::pin(async move { Ok(self.0.clone()) })
            }
        }

        let plugin_id = "org.example.lifecycle";
        let (_tmp, _media_root, _library_id, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[
                HOST_API_USERS_READ,
                HOST_API_USERS_LIFECYCLE,
                HOST_API_NOTIFICATIONS_SEND,
                HOST_API_RUNTIME_PUBLIC_URL,
            ],
            &[
                HOST_API_USERS_READ,
                HOST_API_USERS_LIFECYCLE,
                HOST_API_NOTIFICATIONS_SEND,
                HOST_API_RUNTIME_PUBLIC_URL,
            ],
        )
        .await?;

        let user_bridge = Arc::new(MockUserLifecycle {
            users: StdMutex::new(vec![HostUserRecord {
                id: "u-admin".to_owned(),
                username: "admin".to_owned(),
                display_name: "Admin".to_owned(),
                role: "ADMIN".to_owned(),
                is_admin: true,
                ..Default::default()
            }]),
        });
        let notifier = Arc::new(MockNotifications {
            sent: StdMutex::new(Vec::new()),
        });
        handler.set_user_lifecycle(Some(user_bridge));
        handler.set_notification_dispatcher(Some(notifier.clone()));
        handler.set_runtime_config_reader(Some(Arc::new(MockRuntimeReader(Some(
            "https://media.example.com".to_owned(),
        )))));

        // 1. Create a non-admin user and read it back.
        let created: HostUserMutationResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_USERS_CREATE_METHOD,
                    json!({
                        "username": "alice",
                        "password": "secret-password-123",
                        "displayName": "Alice",
                        "expiresAt": 1_900_000_000_i64,
                        "groupId": "grp_vip"
                    }),
                )
                .await
                .expect("users.create should succeed"),
        )?;
        assert_eq!(created.user.username, "alice");
        assert!(!created.user.is_admin);
        assert_eq!(created.user.group_id.as_deref(), Some("grp_vip"));

        let listed: HostUsersListResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_USERS_LIST_METHOD,
                    json!({ "search": "alice" }),
                )
                .await
                .expect("users.list should succeed"),
        )?;
        assert_eq!(listed.total, 1);
        assert_eq!(listed.users[0].id, created.user.id);

        // 2. Mutating an admin account must be rejected.
        let admin_ban_err = handler
            .dispatch(
                plugin_id,
                HOST_USERS_SET_BAN_STATE_METHOD,
                json!({ "userId": "u-admin", "disabled": true, "reason": "expired" }),
            )
            .await
            .expect_err("plugins must not ban admin accounts");
        assert_eq!(admin_ban_err.code, HOST_PERMISSION_DENIED_CODE);

        // 3. Notification dispatch validates URLs and forwards sanitized payload.
        let bad_url_err = handler
            .dispatch(
                plugin_id,
                HOST_NOTIFICATIONS_SEND_METHOD,
                json!({
                    "title": "Alert",
                    "content": "Body",
                    "detailUrl": "javascript:alert(1)"
                }),
            )
            .await
            .expect_err("non-http URL must be rejected");
        assert_eq!(bad_url_err.code, "INVALID_PARAMS");

        let notify_res: HostNotificationsSendResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_NOTIFICATIONS_SEND_METHOD,
                    json!({
                        "eventType": "account",
                        "title": "Renewal Completed",
                        "content": "User alice renewed for 30 days",
                        "detailUrl": "https://media.example.com/admin"
                    }),
                )
                .await
                .expect("valid notification should dispatch"),
        )?;
        assert!(notify_res.dispatched);
        assert_eq!(notify_res.event_id.as_deref(), Some("evt-1"));
        assert_eq!(
            notifier
                .sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );

        // 4. Runtime public base URL returns normalized base URL.
        let url_res: HostRuntimePublicBaseUrlResult = serde_json::from_value(
            handler
                .dispatch(plugin_id, HOST_RUNTIME_PUBLIC_BASE_URL_METHOD, json!({}))
                .await
                .expect("runtime.getPublicBaseUrl should succeed"),
        )?;
        assert_eq!(
            url_res.public_base_url.as_deref(),
            Some("https://media.example.com")
        );

        Ok(())
    }

    #[tokio::test]
    async fn adr060_organizer_naming_and_p115_proxy_enforce_permissions_and_guardrails()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::plugin_protocol::{
            HOST_API_ORGANIZER_NAMING_READ, HOST_API_P115_PROXY,
        };

        // 1. Missing permission must fail closed with HOST_PERMISSION_DENIED.
        let denied_plugin = "org.example.p115.denied";
        let (_tmp1, _, _, denied_handler, _, _) =
            setup_host_api_fixture(denied_plugin, &[HOST_API_ORGANIZER_NAMING_READ], &[]).await?;
        let err = denied_handler
            .dispatch(
                denied_plugin,
                HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD,
                json!({}),
            )
            .await
            .expect_err("unapproved organizer.naming.read must be rejected");
        assert_eq!(err.code, HOST_PERMISSION_DENIED_CODE);

        let p115_err = denied_handler
            .dispatch(denied_plugin, HOST_P115_LIST_ACCOUNTS_METHOD, json!({}))
            .await
            .expect_err("undeclared p115.proxy must be rejected");
        assert_eq!(p115_err.code, HOST_PERMISSION_DENIED_CODE);

        // 2. Approved plugin on pure Lux (no embedded Hexgate) gets HOST_UNAVAILABLE,
        //    while dangerous parameters fail validation before touching upstream.
        let plugin_id = "org.example.p115.void";
        let (_tmp2, _, _, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[HOST_API_ORGANIZER_NAMING_READ, HOST_API_P115_PROXY],
            &[HOST_API_ORGANIZER_NAMING_READ, HOST_API_P115_PROXY],
        )
        .await?;

        let unavailable_naming = handler
            .dispatch(
                plugin_id,
                HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD,
                json!({}),
            )
            .await
            .expect_err("pure Lux without Hexgate should return HOST_UNAVAILABLE");
        assert_eq!(unavailable_naming.code, "HOST_UNAVAILABLE");

        let unavailable_accounts = handler
            .dispatch(plugin_id, HOST_P115_LIST_ACCOUNTS_METHOD, json!({}))
            .await
            .expect_err("pure Lux without Hexgate should return HOST_UNAVAILABLE");
        assert_eq!(unavailable_accounts.code, "HOST_UNAVAILABLE");

        // Root directory '0' must be rejected for receive, listDirFiles, and deleteFiles.
        let root_receive = handler
            .dispatch(
                plugin_id,
                HOST_P115_SHARE_RECEIVE_METHOD,
                json!({
                    "shareCode": "sw123",
                    "receiveCode": "abcd",
                    "dstDirId": "0",
                    "fileIds": ["12345"]
                }),
            )
            .await
            .expect_err("dstDirId=0 must be rejected");
        assert_eq!(root_receive.code, "INVALID_PARAMS");

        let root_list = handler
            .dispatch(
                plugin_id,
                HOST_P115_LIST_DIR_FILES_METHOD,
                json!({ "cid": "0", "limit": 50 }),
            )
            .await
            .expect_err("cid=0 must be rejected");
        assert_eq!(root_list.code, "INVALID_PARAMS");

        // listDirEntries allows browsing from root '0' (reaches HOST_UNAVAILABLE on pure Lux),
        // while listDirRecursive strictly rejects root '0'.
        let root_browse = handler
            .dispatch(
                plugin_id,
                HOST_P115_LIST_DIR_ENTRIES_METHOD,
                json!({ "cid": "0", "offset": 0, "limit": 100 }),
            )
            .await
            .expect_err(
                "pure Lux without Hexgate should return HOST_UNAVAILABLE for listDirEntries",
            );
        assert_eq!(root_browse.code, "HOST_UNAVAILABLE");

        let root_recursive = handler
            .dispatch(
                plugin_id,
                HOST_P115_LIST_DIR_RECURSIVE_METHOD,
                json!({ "cid": "0", "maxDepth": 4 }),
            )
            .await
            .expect_err("listDirRecursive must reject cid=0");
        assert_eq!(root_recursive.code, "INVALID_PARAMS");

        let root_delete = handler
            .dispatch(
                plugin_id,
                HOST_P115_DELETE_FILES_METHOD,
                json!({ "fileIds": ["0"] }),
            )
            .await
            .expect_err("deleting cid 0 must be rejected");
        assert_eq!(root_delete.code, "INVALID_PARAMS");

        let bad_receive_code = handler
            .dispatch(
                plugin_id,
                HOST_P115_SHARE_SEND_METHOD,
                json!({ "fileIds": ["12345"], "receiveCode": "abc" }),
            )
            .await
            .expect_err("3-char shareSend receiveCode must be rejected");
        assert_eq!(bad_receive_code.code, "INVALID_PARAMS");

        let bad_duration = handler
            .dispatch(
                plugin_id,
                HOST_P115_SHARE_SEND_METHOD,
                json!({ "fileIds": ["12345"], "shareDurationDays": 0 }),
            )
            .await
            .expect_err("shareDurationDays=0 must be rejected");
        assert_eq!(bad_duration.code, "INVALID_PARAMS");

        let oversized_ids: Vec<String> = (1..=201).map(|i| i.to_string()).collect();
        let oversized_delete = handler
            .dispatch(
                plugin_id,
                HOST_P115_DELETE_FILES_METHOD,
                json!({ "fileIds": oversized_ids }),
            )
            .await
            .expect_err("more than 200 fileIds must be rejected");
        assert_eq!(oversized_delete.code, "INVALID_PARAMS");

        Ok(())
    }

    #[tokio::test]
    async fn adr062_hexpool_probe_proxy_enforces_permissions_validation_and_http_contract()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::plugin_protocol::{
            HOST_API_HEXPOOL_PROBE_PROXY, HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD,
            HOST_HEXPOOL_PROBE_LOOKUP_METHOD, HOST_HEXPOOL_PROBE_STATS_METHOD,
            HOST_HEXPOOL_PROBE_STATUS_METHOD, HOST_HEXPOOL_PROBE_SUBMIT_METHOD,
        };
        use axum::{
            Json, Router,
            extract::Query,
            http::{HeaderMap, StatusCode},
            routing::{get, post},
        };

        // 1. Missing permission fails closed with HOST_PERMISSION_DENIED.
        let denied_plugin = "org.lux.sha1-probe-cache.denied";
        let (_tmp1, _, _, denied_handler, _, _) =
            setup_host_api_fixture(denied_plugin, &[HOST_API_HEXPOOL_PROBE_PROXY], &[]).await?;
        let denied_err = denied_handler
            .dispatch(denied_plugin, HOST_HEXPOOL_PROBE_STATUS_METHOD, json!({}))
            .await
            .expect_err("unapproved hexpool.probe.proxy must be rejected");
        assert_eq!(denied_err.code, HOST_PERMISSION_DENIED_CODE);

        // 2. Approved plugin on pure Lux: probeStatus returns available=false, data RPCs return HOST_UNAVAILABLE,
        //    and malformed inputs fail validation before touching upstream.
        let plugin_id = "org.lux.sha1-probe-cache";
        let (_tmp2, _, _, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[HOST_API_HEXPOOL_PROBE_PROXY],
            &[HOST_API_HEXPOOL_PROBE_PROXY],
        )
        .await?;

        let status_val = handler
            .dispatch(plugin_id, HOST_HEXPOOL_PROBE_STATUS_METHOD, json!({}))
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        let status: HostHexPoolProbeStatusResult = serde_json::from_value(status_val)?;
        assert!(!status.available);
        assert!(!status.configured);
        assert!(!status.can_lookup);
        assert!(!status.can_submit);

        let stats_err = handler
            .dispatch(plugin_id, HOST_HEXPOOL_PROBE_STATS_METHOD, json!({}))
            .await
            .expect_err("pure Lux must return HOST_UNAVAILABLE for probeStats");
        assert_eq!(stats_err.code, "HOST_UNAVAILABLE");

        let bad_sha1_err = handler
            .dispatch(
                plugin_id,
                HOST_HEXPOOL_PROBE_LOOKUP_METHOD,
                json!({ "sha1": "not-a-sha1" }),
            )
            .await
            .expect_err("invalid sha1 must be rejected");
        assert_eq!(bad_sha1_err.code, "INVALID_PARAMS");

        let empty_batch_err = handler
            .dispatch(
                plugin_id,
                HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD,
                json!({ "items": [] }),
            )
            .await
            .expect_err("empty batch must be rejected");
        assert_eq!(empty_batch_err.code, "INVALID_PARAMS");

        let thumb_submit_err = handler
            .dispatch(
                plugin_id,
                HOST_HEXPOOL_PROBE_SUBMIT_METHOD,
                json!({
                    "items": [{
                        "sha1": "0123456789abcdef0123456789abcdef01234567",
                        "fileSize": 1024,
                        "media": {
                            "container": "matroska",
                            "sourceSize": 1024,
                            "durationTicks": 10_000_000,
                            "bitrate": 8000,
                            "streams": [{
                                "streamIndex": 0,
                                "streamType": "VIDEO",
                                "codec": "hevc",
                                "language": null,
                                "title": null,
                                "isDefault": true,
                                "isForced": false,
                                "details": {}
                            }],
                            "thumbnailJpegBase64": "/9j/4AAQ"
                        }
                    }]
                }),
            )
            .await
            .expect_err("thumbnail in submit payload must be rejected");
        assert_eq!(thumb_submit_err.code, "INVALID_PARAMS");

        // 3. URL masking strips userinfo, path, and query parameters; status ignores assist_enabled=false.
        let mut hp_cfg = hexgate_core::HexPoolConfig::default();
        hp_cfg.pool_url =
            "https://user:secret@pool.example.com:8443/custom/path?token=leak".to_owned();
        hp_cfg.node_token = "hp_node_super_secret".to_owned();
        hp_cfg.node_id = "node-42".to_owned();
        hp_cfg.node_name = "nas-home".to_owned();
        hp_cfg.approval_status = "approved".to_owned();
        hp_cfg.assist_enabled = false;
        let masked_status = build_hexpool_probe_status(&hp_cfg);
        assert!(masked_status.available);
        assert!(masked_status.configured);
        assert!(masked_status.can_lookup);
        assert!(masked_status.can_submit);
        assert_eq!(
            masked_status.pool_url_masked.as_deref(),
            Some("https://pool.example.com:8443")
        );

        // 4. End-to-end HTTP proxy contract against local mock HexPool server.
        let sha1_hit = "0123456789ABCDEF0123456789ABCDEF01234567";
        let sha1_miss = "FEDCBA9876543210FEDCBA9876543210FEDCBA98";
        let app = Router::new()
            .route(
                "/hexpool/v1/ffprobe/stats",
                get(|headers: HeaderMap| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer secret-token")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "total_entries": 120,
                            "verified_entries": 45,
                            "total_hits": 987,
                            "unique_contributors": 9,
                            "updated_at": "2026-01-01T00:00:00Z"
                        })),
                    )
                }),
            )
            .route(
                "/hexpool/v1/ffprobe/lookup",
                get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer secret-token")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"})));
                    }
                    if q.get("sha1").map(String::as_str) == Some(sha1_hit) {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "hit": true,
                                "sha1": sha1_hit,
                                "file_size": 4096,
                                "quality_score": 820,
                                "verified_count": 3,
                                "media": {
                                    "container": "matroska",
                                    "sourceSize": 4096,
                                    "durationTicks": 600_000_000,
                                    "bitrate": 5_000_000,
                                    "streams": [{
                                        "streamIndex": 0,
                                        "streamType": "VIDEO",
                                        "codec": "hevc",
                                        "language": null,
                                        "title": null,
                                        "isDefault": true,
                                        "isForced": false,
                                        "details": {"width": 3840, "height": 2160}
                                    }]
                                }
                            })),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({"hit": false})))
                    }
                }),
            )
            .route(
                "/hexpool/v1/ffprobe/batch-lookup",
                post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer secret-token")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"})));
                    }
                    let count = body["items"].as_array().map_or(0, Vec::len);
                    assert_eq!(count, 2);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "results": [
                                {
                                    "sha1": sha1_hit,
                                    "hit": true,
                                    "file_size": 4096,
                                    "quality_score": 820,
                                    "verified_count": 3,
                                    "media": {
                                        "container": "matroska",
                                        "sourceSize": 4096,
                                        "durationTicks": 600_000_000,
                                        "bitrate": 5_000_000,
                                        "streams": [{
                                            "streamIndex": 0,
                                            "streamType": "VIDEO",
                                            "codec": "hevc",
                                            "language": null,
                                            "title": null,
                                            "isDefault": true,
                                            "isForced": false,
                                            "details": {}
                                        }]
                                    }
                                },
                                {
                                    "sha1": sha1_miss,
                                    "hit": false
                                }
                            ]
                        })),
                    )
                }),
            )
            .route(
                "/hexpool/v1/ffprobe/submit",
                post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        == Some("Bearer rate-limited")
                    {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({"error": "rate_limited"})),
                        );
                    }
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer secret-token")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"})));
                    }
                    assert_eq!(body["schema_version"], 1);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "accepted": 1,
                            "upgraded": 0,
                            "corroborated": 0,
                            "ignored": 0,
                            "rejected": 0,
                            "details": [{"sha1": "0123456789ABCDEF0123456789ABCDEF01234567", "status": "accepted"}]
                        })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://{addr}");

        let stats = handler
            .hexpool_probe_stats_at(&base_url, "secret-token")
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        assert_eq!(stats.total_entries, 120);
        assert_eq!(stats.verified_entries, 45);
        assert!(stats.latency_ms.is_some());

        let hit = handler
            .hexpool_probe_lookup_at(&base_url, "secret-token", sha1_hit, Some(4096))
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        assert!(hit.hit);
        assert_eq!(hit.quality_score, Some(820));
        assert_eq!(hit.media.as_ref().map(|m| m.streams.len()), Some(1));

        let miss = handler
            .hexpool_probe_lookup_at(&base_url, "secret-token", sha1_miss, None)
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        assert!(!miss.hit);
        assert!(miss.media.is_none());

        let batch = handler
            .hexpool_probe_batch_lookup_at(
                &base_url,
                "secret-token",
                vec![
                    HexPoolWireBatchLookupItem {
                        sha1: sha1_hit.to_owned(),
                        file_size: Some(4096),
                    },
                    HexPoolWireBatchLookupItem {
                        sha1: sha1_miss.to_owned(),
                        file_size: None,
                    },
                ],
            )
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        assert_eq!(batch.results.len(), 2);
        assert!(batch.results[0].hit);
        assert!(!batch.results[1].hit);

        let submit = handler
            .hexpool_probe_submit_at(
                &base_url,
                "secret-token",
                vec![HexPoolWireSubmitItem {
                    sha1: sha1_hit.to_owned(),
                    file_size: 4096,
                    media: hit.media.expect("media present"),
                    probed_by: Some("lux-container-probe/1".to_owned()),
                }],
            )
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        assert_eq!(submit.accepted, 1);

        let auth_err = handler
            .hexpool_probe_stats_at(&base_url, "wrong-token")
            .await
            .expect_err("401 must map to HEXPOOL_AUTH_ERROR");
        assert_eq!(auth_err.code, "HEXPOOL_AUTH_ERROR");

        let rl_err = handler
            .hexpool_probe_submit_at(&base_url, "rate-limited", vec![])
            .await
            .expect_err("429 must map to HEXPOOL_RATE_LIMITED");
        assert_eq!(rl_err.code, "HEXPOOL_RATE_LIMITED");

        server_task.abort();
        Ok(())
    }

    #[test]
    fn validate_p115_numeric_id_rejects_leading_zeros_and_multi_zero_root_bypasses() {
        assert_eq!(
            validate_p115_numeric_id("0", "cid", true).expect("root allowed"),
            "0"
        );
        assert_eq!(
            validate_p115_numeric_id("12345", "cid", false).expect("valid numeric id"),
            "12345"
        );
        for bad in ["0", "00", "000", "0123", "0001"] {
            let err = validate_p115_numeric_id(bad, "cid", false)
                .expect_err("must reject zero or leading-zero ID");
            assert_eq!(err.code, "INVALID_PARAMS", "bad={bad}");
        }
        for bad_even_when_zero_allowed in ["00", "000", "0123", "0001"] {
            let err = validate_p115_numeric_id(bad_even_when_zero_allowed, "cid", true)
                .expect_err("must reject leading-zero multi-digit ID");
            assert_eq!(
                err.code, "INVALID_PARAMS",
                "bad={bad_even_when_zero_allowed}"
            );
        }
    }

    #[tokio::test]
    async fn plugin_task_tracker_evicts_oldest_finished_runs_without_evicting_active_runs() {
        let tracker = PluginTaskTracker::default();
        assert!(
            tracker
                .try_start(
                    "org.example.p",
                    "PLUGIN_TASK:active",
                    "global",
                    "run-active"
                )
                .await
        );

        let total_finished = MAX_FINISHED_PLUGIN_TASK_RUNS + 10;
        for idx in 0..total_finished {
            let run_id = format!("run-finished-{idx}");
            assert!(
                tracker
                    .try_start("org.example.p", "PLUGIN_TASK:batch", "global", &run_id)
                    .await
            );
            tracker
                .finish("org.example.p", "PLUGIN_TASK:batch", "global", &run_id)
                .await;
        }

        // Active run must never be evicted.
        assert!(tracker.snapshot("run-active").await.is_some());
        // Oldest 10 finished runs must be evicted.
        for idx in 0..10 {
            assert!(
                tracker
                    .snapshot(&format!("run-finished-{idx}"))
                    .await
                    .is_none(),
                "expected run-finished-{idx} to be evicted"
            );
        }
        // Most recent MAX_FINISHED_PLUGIN_TASK_RUNS finished runs remain available.
        for idx in 10..total_finished {
            assert!(
                tracker
                    .snapshot(&format!("run-finished-{idx}"))
                    .await
                    .is_some(),
                "expected run-finished-{idx} to remain cached"
            );
        }
    }

    #[tokio::test]
    async fn users_create_validates_expires_at_before_calling_bridge()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::application::plugin_protocol::HOST_API_USERS_LIFECYCLE;

        struct CountingBridge {
            create_calls: AtomicUsize,
        }

        impl HostUserLifecycleBridge for CountingBridge {
            fn get_user<'a>(&'a self, _user_id: String) -> HostUserLookupFuture<'a> {
                Box::pin(async { Ok(None) })
            }

            fn resolve_by_username<'a>(&'a self, _username: String) -> HostUserLookupFuture<'a> {
                Box::pin(async { Ok(None) })
            }

            fn list_users<'a>(&'a self, _request: HostUsersListRequest) -> HostUserListFuture<'a> {
                Box::pin(async {
                    Ok(HostUsersListResult {
                        users: Vec::new(),
                        total: 0,
                        offset: 0,
                        limit: 50,
                    })
                })
            }

            fn create_user<'a>(
                &'a self,
                _plugin_id: String,
                _request: HostUsersCreateRequest,
            ) -> HostUserMutationFuture<'a> {
                self.create_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Err(rpc_error(
                        "UNEXPECTED",
                        "bridge should not have been invoked",
                    ))
                })
            }

            fn set_expiration<'a>(
                &'a self,
                _plugin_id: String,
                _request: HostUsersSetExpirationRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async { Err(rpc_error("UNEXPECTED", "unused")) })
            }

            fn set_ban_state<'a>(
                &'a self,
                _plugin_id: String,
                _request: HostUsersSetBanStateRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async { Err(rpc_error("UNEXPECTED", "unused")) })
            }

            fn set_group<'a>(
                &'a self,
                _plugin_id: String,
                _request: HostUsersSetGroupRequest,
            ) -> HostUserMutationFuture<'a> {
                Box::pin(async { Err(rpc_error("UNEXPECTED", "unused")) })
            }
        }

        let plugin_id = "org.example.users-validate";
        let (_tmp, _, _, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[HOST_API_USERS_LIFECYCLE],
            &[HOST_API_USERS_LIFECYCLE],
        )
        .await?;
        let bridge = Arc::new(CountingBridge {
            create_calls: AtomicUsize::new(0),
        });
        handler.set_user_lifecycle(Some(bridge.clone()));

        let err = handler
            .dispatch(
                plugin_id,
                HOST_USERS_CREATE_METHOD,
                json!({
                    "username": "bob",
                    "password": "secret-password-123",
                    "expiresAt": i64::MAX
                }),
            )
            .await
            .expect_err("out-of-range expiresAt must fail before calling bridge");
        assert_eq!(err.code, "INVALID_PARAMS");
        assert_eq!(bridge.create_calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn metadata_only_writes_plugin_subtitle_and_danmaku_to_custom_metadata_dir_on_readonly_media()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::{
            metadata_paths::{is_metadata_managed_path, resolve_existing_metadata_managed_file},
            metadata_writeback::MetadataWriteTarget,
            plugin_protocol::{
                HOST_API_SIDECAR_DANMAKU_WRITE, HOST_API_SIDECAR_SUBTITLE_WRITE,
                HostSidecarWriteDanmakuResult,
            },
            settings::MediaStrategySettings,
        };

        #[cfg(unix)]
        struct RestoreModeOnDrop(PathBuf);
        #[cfg(unix)]
        impl Drop for RestoreModeOnDrop {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let plugin_id = "org.example.sidecar-ro";
        let (tmp, media_root, library_id, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[
                HOST_API_SIDECAR_SUBTITLE_WRITE,
                HOST_API_SIDECAR_DANMAKU_WRITE,
            ],
            &[
                HOST_API_SIDECAR_SUBTITLE_WRITE,
                HOST_API_SIDECAR_DANMAKU_WRITE,
            ],
        )
        .await?;

        let custom_metadata_dir = tmp.path().join("custom-metadata");
        tokio::fs::create_dir_all(&custom_metadata_dir).await?;
        handler.set_metadata_dir(custom_metadata_dir.clone());

        let strategy_json = serde_json::to_string(&MediaStrategySettings {
            metadata_write_target: Some(MetadataWriteTarget::MetadataOnly.as_str().to_owned()),
            ..MediaStrategySettings::default()
        })?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(&strategy_json)
            .bind(library_id.to_string())
            .execute(handler.database.pool())
            .await?;

        let root_id: String =
            sqlx::query_scalar("SELECT id FROM library_roots WHERE library_id = ?")
                .bind(library_id.to_string())
                .fetch_one(handler.database.pool())
                .await?;
        tokio::fs::write(media_root.join("Movie.mkv"), b"video").await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('ro-entry-1', ?, 'Movie.mkv', 'FILE', 5, 1, 'g1', 0)",
        )
        .bind(&root_id)
        .execute(handler.database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES ('ro-item-1', ?, 'MOVIE', 'Readonly Movie', 'readonly movie',
                       'LOCAL_CONFIRMED', 1)",
        )
        .bind(library_id.to_string())
        .execute(handler.database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
             VALUES ('ro-source-1', 'ro-item-1', 'LOCAL_FILE', 'ro-entry-1', 1)",
        )
        .execute(handler.database.pool())
        .await?;

        #[cfg(unix)]
        let _restore_guard = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o555))?;
            RestoreModeOnDrop(media_root.clone())
        };

        // 1. Subtitle write via host.sidecar.writeSubtitle goes to custom_metadata_dir.
        let subtitle_v1 = "1\n00:00:01,000 --> 00:00:03,000\n你好世界\n";
        let sub_written: HostSidecarWriteSubtitleResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_SIDECAR_WRITE_SUBTITLE_METHOD,
                    json!({
                        "itemId": "ro-item-1",
                        "language": "zh-CN",
                        "format": "srt",
                        "content": subtitle_v1,
                        "overwrite": false
                    }),
                )
                .await
                .expect("subtitle write in METADATA_ONLY must succeed on :ro media"),
        )?;
        assert!(sub_written.ok);
        assert_eq!(sub_written.media_source_id, "ro-source-1");
        let external_path: String = sqlx::query_scalar(
            "SELECT external_path FROM media_streams
             WHERE media_source_id = 'ro-source-1' AND stream_index = ?",
        )
        .bind(sub_written.stream_index)
        .fetch_one(handler.database.pool())
        .await?;
        assert!(is_metadata_managed_path(&external_path));
        assert!(external_path.ends_with("/subtitles/ro-source-1.zh-cn.srt"));
        let resolved_sub =
            resolve_existing_metadata_managed_file(&custom_metadata_dir, &external_path)
                .await
                .expect("written subtitle should resolve inside custom metadata dir");
        assert_eq!(tokio::fs::read_to_string(&resolved_sub).await?, subtitle_v1);

        // overwrite=false conflicts, overwrite=true updates.
        let sub_conflict = handler
            .dispatch(
                plugin_id,
                HOST_SIDECAR_WRITE_SUBTITLE_METHOD,
                json!({
                    "itemId": "ro-item-1",
                    "language": "zh-CN",
                    "format": "srt",
                    "content": "1\n00:00:01,000 --> 00:00:02,000\nupdated\n",
                    "overwrite": false
                }),
            )
            .await
            .expect_err("duplicate subtitle without overwrite must conflict");
        assert_eq!(sub_conflict.code, "HOST_CONFLICT");

        let subtitle_v2 = "1\n00:00:01,000 --> 00:00:04,000\n更新后的字幕\n";
        let _: HostSidecarWriteSubtitleResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_SIDECAR_WRITE_SUBTITLE_METHOD,
                    json!({
                        "itemId": "ro-item-1",
                        "language": "zh-CN",
                        "format": "srt",
                        "content": subtitle_v2,
                        "overwrite": true
                    }),
                )
                .await
                .expect("subtitle overwrite=true must succeed"),
        )?;
        assert_eq!(tokio::fs::read_to_string(&resolved_sub).await?, subtitle_v2);

        // 2. Danmaku write via host.sidecar.writeDanmaku goes to custom_metadata_dir.
        let danmaku_xml = r#"<i><d p="1.5,1,25,16777215,0,0,0,0">plugin danmaku</d></i>"#;
        let danmaku_written: HostSidecarWriteDanmakuResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_SIDECAR_WRITE_DANMAKU_METHOD,
                    json!({
                        "itemId": "ro-item-1",
                        "xml": danmaku_xml,
                        "overwrite": false
                    }),
                )
                .await
                .expect("danmaku write in METADATA_ONLY must succeed on :ro media"),
        )?;
        assert!(danmaku_written.ok);
        let track_rel: String = sqlx::query_scalar(
            "SELECT relative_path FROM danmaku_tracks WHERE media_source_id = 'ro-source-1'",
        )
        .fetch_one(handler.database.pool())
        .await?;
        assert!(is_metadata_managed_path(&track_rel));
        assert!(track_rel.ends_with("/danmaku/ro-source-1.xml"));
        let resolved_danmaku =
            resolve_existing_metadata_managed_file(&custom_metadata_dir, &track_rel)
                .await
                .expect("written danmaku should resolve inside custom metadata dir");
        assert_eq!(
            tokio::fs::read_to_string(&resolved_danmaku).await?,
            danmaku_xml
        );

        let danmaku_conflict = handler
            .dispatch(
                plugin_id,
                HOST_SIDECAR_WRITE_DANMAKU_METHOD,
                json!({
                    "itemId": "ro-item-1",
                    "xml": danmaku_xml,
                    "overwrite": false
                }),
            )
            .await
            .expect_err("duplicate danmaku without overwrite must conflict");
        assert_eq!(danmaku_conflict.code, "HOST_CONFLICT");

        // 3. Media directory remained completely untouched (only Movie.mkv exists).
        let mut entries = tokio::fs::read_dir(&media_root).await?;
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["Movie.mkv".to_owned()]);
        Ok(())
    }

    #[tokio::test]
    async fn host_user_lifecycle_list_users_paginates_and_filters_in_storage()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: root.path().to_path_buf(),
        };
        let database = Database::connect(&config).await?;
        let users = UserStore::new(database.clone())?;
        users
            .create_user("alice", "Alice Wonderland", "Str0ngPass!", false)
            .await?;
        users
            .create_user("bob", "Bob Builder", "Str0ngPass!", false)
            .await?;
        users
            .create_user("alicia", "Alicia Keys", "Str0ngPass!", false)
            .await?;
        let plugins =
            crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
                database.clone(),
                root.path().to_path_buf(),
            );
        let bridge = LuxHostUserLifecycleBridge::new(users, plugins);

        let filtered = bridge
            .list_users(HostUsersListRequest {
                search: Some("ali".to_owned()),
                offset: 0,
                limit: Some(10),
            })
            .await
            .expect("filtered user list must succeed");
        assert_eq!(filtered.total, 2);
        assert_eq!(filtered.users.len(), 2);

        let paged = bridge
            .list_users(HostUsersListRequest {
                search: None,
                offset: 1,
                limit: Some(1),
            })
            .await
            .expect("paged user list must succeed");
        assert_eq!(paged.total, 3);
        assert_eq!(paged.users.len(), 1);
        assert_eq!(paged.offset, 1);
        assert_eq!(paged.limit, 1);
        Ok(())
    }
}
