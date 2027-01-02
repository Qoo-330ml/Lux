use super::*;

/// Row of `find_web_session`: the session token hashes plus the enabled user's authorization
/// flags. The five 0/1 flag columns become `bool` in [`StoredWebSession::from`].
#[derive(Debug, sqlx::FromRow)]
pub(super) struct WebSessionRow {
    csrf_token_hash: Vec<u8>,
    device_id: Option<String>,
    user_id: String,
    username_normalized: String,
    display_name: String,
    has_password: i64,
    is_disabled: i64,
    is_admin: i64,
    can_manage_server: i64,
    can_remote_access: i64,
    can_download: i64,
    last_login_at: Option<i64>,
    last_activity_at: Option<i64>,
}

impl From<WebSessionRow> for StoredWebSession {
    fn from(row: WebSessionRow) -> Self {
        Self {
            csrf_token_hash: row.csrf_token_hash,
            device_id: row.device_id,
            user_id: row.user_id,
            username_normalized: row.username_normalized,
            display_name: row.display_name,
            has_password: row.has_password != 0,
            is_disabled: row.is_disabled != 0,
            is_admin: row.is_admin != 0,
            can_manage_server: row.can_manage_server != 0,
            can_remote_access: row.can_remote_access != 0,
            can_download: row.can_download != 0,
            last_login_at: row.last_login_at,
            last_activity_at: row.last_activity_at,
        }
    }
}

/// Row of the two web-session summary pages: one active session and whether it is the caller's.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct WebSessionSummaryRow {
    id: String,
    created_at: i64,
    updated_at: i64,
    expires_at: i64,
    last_seen_at: Option<i64>,
    is_current: i64,
}

impl From<WebSessionSummaryRow> for StoredWebSessionSummary {
    fn from(row: WebSessionSummaryRow) -> Self {
        Self {
            id: row.id,
            created_at: row.created_at,
            updated_at: row.updated_at,
            expires_at: row.expires_at,
            last_seen_at: row.last_seen_at,
            is_current: row.is_current != 0,
        }
    }
}

impl Database {
    pub(crate) async fn create_access_token(
        &self,
        token: NewAccessToken<'_>,
    ) -> Result<(), StorageError> {
        let expires_at = current_unix_timestamp().saturating_add(EMBY_ACCESS_TOKEN_TTL_SECONDS);
        self.query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name,
                device_name, client_version, device_type, expires_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(token.id)
        .bind(token.token_hash)
        .bind(token.user_id)
        .bind(token.device_id)
        .bind(token.client_name)
        .bind(token.device_name)
        .bind(token.client_version)
        .bind(token.device_type)
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn revoke_access_token(&self, token_hash: &[u8]) -> Result<(), StorageError> {
        self.query(
            "UPDATE access_tokens
             SET revoked_at = unixepoch(), updated_at = unixepoch()
             WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(token_hash)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        // A revocation must reach the next request instead of waiting for the principal cache TTL.
        self.auth_cache().invalidate_credentials();
        Ok(())
    }

    pub(crate) async fn has_valid_access_token(
        &self,
        token_hash: &[u8],
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM access_tokens
                WHERE token_hash = ? AND revoked_at IS NULL AND scope = 'FULL'
                  AND (expires_at IS NULL OR expires_at > unixepoch())
            ) THEN 1 ELSE 0 END",
        )
        .bind(token_hash)
        .fetch_one(self.read_pool())
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn create_web_session(
        &self,
        id: &str,
        user_id: &str,
        session_token_hash: &[u8],
        csrf_token_hash: &[u8],
        lifetime_seconds: i64,
    ) -> Result<(), StorageError> {
        self.create_web_session_with_device(
            id,
            user_id,
            session_token_hash,
            csrf_token_hash,
            None,
            lifetime_seconds,
        )
        .await
    }

    pub(crate) async fn create_web_session_with_device(
        &self,
        id: &str,
        user_id: &str,
        session_token_hash: &[u8],
        csrf_token_hash: &[u8],
        device_id: Option<&str>,
        lifetime_seconds: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO web_sessions (
                id, user_id, session_token_hash, csrf_token_hash, expires_at, device_id
            ) VALUES (?, ?, ?, ?, unixepoch() + ?, ?)",
        )
        .bind(id)
        .bind(user_id)
        .bind(session_token_hash)
        .bind(csrf_token_hash)
        .bind(lifetime_seconds)
        .bind(device_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_web_session(
        &self,
        session_token_hash: &[u8],
    ) -> Result<Option<StoredWebSession>, StorageError> {
        self.query_as::<WebSessionRow>(
            "SELECT ws.csrf_token_hash, ws.device_id, u.id AS user_id,
                    u.username_normalized, u.display_name, u.has_password,
                    u.is_disabled, u.is_admin, u.can_manage_server,
                    u.can_remote_access, u.can_download, u.last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = u.id),
                        u.last_login_at
                    ) AS last_activity_at
             FROM web_sessions ws
             JOIN users u ON u.id = ws.user_id
             WHERE ws.session_token_hash = ?
               AND ws.revoked_at IS NULL
               AND ws.expires_at > unixepoch()",
        )
        .bind(session_token_hash)
        .fetch_optional(self.read_pool())
        .await
        .map(|row| row.map(StoredWebSession::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn revoke_web_session(
        &self,
        session_token_hash: &[u8],
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE web_sessions
             SET revoked_at = unixepoch(), updated_at = unixepoch()
             WHERE session_token_hash = ? AND revoked_at IS NULL",
        )
        .bind(session_token_hash)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.auth_cache().invalidate_credentials();
        Ok(())
    }

    /// Revokes every active web session of a user, optionally keeping the caller's own session.
    pub(crate) async fn revoke_all_web_sessions_for_user(
        &self,
        user_id: &str,
        keep_session_token_hash: Option<&[u8]>,
    ) -> Result<u64, StorageError> {
        let statement = match keep_session_token_hash {
            Some(keep) => self
                .query(
                    "UPDATE web_sessions
                     SET revoked_at = unixepoch(), updated_at = unixepoch()
                     WHERE user_id = ? AND revoked_at IS NULL AND session_token_hash <> ?",
                )
                .bind(user_id)
                .bind(keep),
            None => self
                .query(
                    "UPDATE web_sessions
                     SET revoked_at = unixepoch(), updated_at = unixepoch()
                     WHERE user_id = ? AND revoked_at IS NULL",
                )
                .bind(user_id),
        };
        let revoked = statement
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        if revoked > 0 {
            self.auth_cache().invalidate_credentials();
            self.auth_cache().invalidate_users();
        }
        Ok(revoked)
    }

    pub(crate) async fn list_web_session_summaries(
        &self,
        user_id: &str,
        current_session_token_hash: &[u8],
    ) -> Result<Vec<StoredWebSessionSummary>, StorageError> {
        self.query_as::<WebSessionSummaryRow>(
            "SELECT id, created_at, updated_at, expires_at, last_seen_at,
                    session_token_hash = ? AS is_current
             FROM web_sessions
             WHERE user_id = ? AND revoked_at IS NULL AND expires_at > unixepoch()
             ORDER BY updated_at DESC, id DESC",
        )
        .bind(current_session_token_hash)
        .bind(user_id)
        .fetch_all(self.read_pool())
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredWebSessionSummary::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_web_session_summaries_page(
        &self,
        user_id: &str,
        current_session_token_hash: &[u8],
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<StoredWebSessionSummary>, i64), StorageError> {
        let page_size = page_size.clamp(1, 100);
        let offset = offset.max(0);
        let total_count = self
            .query_scalar(
                "SELECT COUNT(*) FROM web_sessions
                 WHERE user_id = ? AND revoked_at IS NULL AND expires_at > unixepoch()",
            )
            .bind(user_id)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let sessions = self
            .query_as::<WebSessionSummaryRow>(
                "SELECT id, created_at, updated_at, expires_at, last_seen_at,
                        session_token_hash = ? AS is_current
                 FROM web_sessions
                 WHERE user_id = ? AND revoked_at IS NULL AND expires_at > unixepoch()
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(current_session_token_hash)
            .bind(user_id)
            .bind(page_size)
            .bind(offset)
            .fetch_all(self.read_pool())
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(StoredWebSessionSummary::from)
                    .collect()
            })
            .map_err(self.sqlx_err())?;
        Ok((sessions, total_count))
    }

    pub(crate) async fn revoke_web_session_by_id(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<bool, StorageError> {
        let revoked = self
            .query(
                "UPDATE web_sessions
                 SET revoked_at = unixepoch(), updated_at = unixepoch()
                 WHERE id = ? AND user_id = ? AND revoked_at IS NULL
                   AND expires_at > unixepoch()",
            )
            .bind(session_id)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if revoked {
            self.auth_cache().invalidate_credentials();
            self.auth_cache().invalidate_users();
        }
        Ok(revoked)
    }

    pub(crate) async fn is_active_web_session_token(
        &self,
        user_id: &str,
        session_id: &str,
        session_token_hash: &[u8],
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM web_sessions
                WHERE user_id = ? AND id = ? AND session_token_hash = ?
                  AND revoked_at IS NULL AND expires_at > unixepoch()
            ) THEN 1 ELSE 0 END",
        )
        .bind(user_id)
        .bind(session_id)
        .bind(session_token_hash)
        .fetch_one(self.read_pool())
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }
}
