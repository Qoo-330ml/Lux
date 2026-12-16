use super::*;

const MAX_LOGIN_BACKGROUND_CACHE_BYTES: usize = 256 * 1024;

impl Database {
    pub(crate) async fn trusted_proxy_cidrs_json(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'trusted_proxy_cidrs'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Stores the raw JSON of the trusted-proxy CIDR setting.
    ///
    /// This is the one write path for `server_settings.trusted_proxy_cidrs`: the admin settings
    /// write uses it, and it is public so an embedding test can change the setting the same way
    /// instead of writing the row behind the reader cache. Callers pass the normalized JSON that
    /// `crate::application::settings` validates.
    ///
    /// # Caching
    ///
    /// The access-IP resolver keeps the parsed list in memory. The epoch bump below runs after the
    /// commit, so a read that starts once this call returned is guaranteed to refill from the new
    /// value; keep the order (commit, then bump) if this body is ever refactored.
    pub async fn set_trusted_proxy_cidrs_json(&self, value: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('trusted_proxy_cidrs', ?)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value, updated_at = unixepoch()",
        )
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        // The access-IP resolver caches the parsed list; bump after the commit so the first read
        // that starts once this returned refills from the new value.
        self.access_changes.invalidate_trusted_proxy_cidrs();
        Ok(())
    }

    pub(crate) async fn new_user_permissions_json(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'new_user_permissions'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_new_user_permissions_json(
        &self,
        value: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('new_user_permissions', ?)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value, updated_at = unixepoch()",
        )
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn user_permission_presets_json(
        &self,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'user_permission_presets'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn compare_and_set_user_permission_presets_json(
        &self,
        expected: Option<&str>,
        value: &str,
    ) -> Result<bool, StorageError> {
        let result = if let Some(expected) = expected {
            self.query(
                "UPDATE server_settings
                 SET value = ?, updated_at = unixepoch()
                 WHERE key = 'user_permission_presets' AND value = ?",
            )
            .bind(value)
            .bind(expected)
            .execute(&self.pool)
            .await
        } else {
            self.query(
                "INSERT INTO server_settings (key, value)
                 VALUES ('user_permission_presets', ?)
                 ON CONFLICT(key) DO NOTHING",
            )
            .bind(value)
            .execute(&self.pool)
            .await
        }
        .map_err(self.sqlx_err())?;

        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn set_server_settings(
        &self,
        percent: i64,
        min_ticks: i64,
        media_strategy: &str,
        force_admin_library_order: bool,
        login_background_source: &str,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let settings = [
            ("resume_played_percent", percent.to_string()),
            ("resume_min_ticks", min_ticks.to_string()),
            ("media_strategy", media_strategy.to_owned()),
            (
                "force_admin_library_order",
                if force_admin_library_order { "1" } else { "0" }.to_owned(),
            ),
            (
                "login_background_source",
                login_background_source.to_owned(),
            ),
        ];
        let values = std::iter::repeat_n("(?, ?)", settings.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = self.query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO server_settings (key, value)
             VALUES {values}
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = unixepoch()"
        )));
        for (key, value) in settings {
            statement = statement.bind(key).bind(value);
        }
        statement
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn server_name(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'server_name'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_server_name(&self, name: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('server_name', ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = unixepoch()",
        )
        .bind(name)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn media_strategy_settings(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'media_strategy'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn transcoding_settings(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'transcoding'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_transcoding_settings(&self, value: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('transcoding', ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = unixepoch()",
        )
        .bind(value)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn login_background_source(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'login_background_source'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn upsert_login_background_plugin_cache(
        &self,
        plugin_id: &str,
        payload_json: &str,
        refreshed_at: i64,
    ) -> Result<(), StorageError> {
        if payload_json.len() > MAX_LOGIN_BACKGROUND_CACHE_BYTES || refreshed_at <= 0 {
            return Err(StorageError::Serialization(
                "login background cache value is outside the allowed bounds".to_owned(),
            ));
        }
        self.query(
            "INSERT INTO login_background_plugin_cache (plugin_id, payload_json, refreshed_at)
             VALUES (?, ?, ?)
             ON CONFLICT(plugin_id) DO UPDATE SET
                 payload_json = excluded.payload_json,
                 refreshed_at = excluded.refreshed_at",
        )
        .bind(plugin_id)
        .bind(payload_json)
        .bind(refreshed_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn login_background_plugin_cache(
        &self,
        plugin_id: &str,
    ) -> Result<Option<(String, i64)>, StorageError> {
        self.query_as::<(String, i64)>(
            "SELECT payload_json, refreshed_at
             FROM login_background_plugin_cache
             WHERE plugin_id = ?",
        )
        .bind(plugin_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_login_background_plugin_cache(
        &self,
        plugin_id: &str,
    ) -> Result<(), StorageError> {
        self.query("DELETE FROM login_background_plugin_cache WHERE plugin_id = ?")
            .bind(plugin_id)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }
}
