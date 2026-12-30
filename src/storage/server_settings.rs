use std::sync::{
    RwLock,
    atomic::{AtomicU64, Ordering},
};

use super::*;

const MAX_LOGIN_BACKGROUND_CACHE_BYTES: usize = 256 * 1024;

#[derive(Clone)]
struct CachedServerSetting {
    epoch: u64,
    value: Option<String>,
}

/// Per-`Database` epoch-invalidated cache for hot read-only `server_settings` keys.
///
/// Owned by [`Database`] (never a process-global static) so concurrent test databases stay
/// completely isolated. Every write path invalidates after commit by bumping `epoch` and dropping
/// cached entries; concurrent readers that started under an older epoch never overwrite newer state.
#[derive(Default)]
pub(super) struct ServerSettingsCache {
    epoch: AtomicU64,
    entries: RwLock<HashMap<&'static str, CachedServerSetting>>,
}

impl ServerSettingsCache {
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub(super) fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.clear();
    }

    fn invalidate_key(&self, key: &'static str) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.remove(key);
    }

    fn get(&self, key: &'static str, expected_epoch: u64) -> Option<Option<String>> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = entries.get(key)?;
        (cached.epoch == expected_epoch).then(|| cached.value.clone())
    }

    fn insert_if_epoch(&self, key: &'static str, expected_epoch: u64, value: Option<String>) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.epoch() != expected_epoch {
            return;
        }
        entries.insert(
            key,
            CachedServerSetting {
                epoch: expected_epoch,
                value,
            },
        );
    }
}

impl Database {
    async fn cached_hot_server_setting(
        &self,
        key: &'static str,
    ) -> Result<Option<String>, StorageError> {
        let epoch = self.server_settings_cache.epoch();
        if let Some(cached) = self.server_settings_cache.get(key, epoch) {
            return Ok(cached);
        }
        let value: Option<String> = self
            .query_scalar("SELECT value FROM server_settings WHERE key = ?")
            .bind(key)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        self.server_settings_cache
            .insert_if_epoch(key, epoch, value.clone());
        Ok(value)
    }

    /// Fetches multiple `server_settings` keys in a single `IN (...)` query on the read pool.
    pub(crate) async fn list_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, StorageError> {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = sql_placeholders(keys.len());
        let query = format!("SELECT key, value FROM server_settings WHERE key IN ({placeholders})");
        let mut statement = self.query_as_dynamic::<(String, String)>(sqlx::AssertSqlSafe(query));
        for key in keys {
            statement = statement.bind(*key);
        }
        let rows = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().collect())
    }

    /// Cached read of `force_admin_library_order` for hot Emby/Web library ordering paths.
    pub(crate) async fn cached_force_admin_library_order(&self) -> Result<bool, StorageError> {
        Ok(self
            .cached_hot_server_setting("force_admin_library_order")
            .await?
            .as_deref()
            == Some("1"))
    }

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
        self.server_settings_cache
            .invalidate_key("trusted_proxy_cidrs");
        Ok(())
    }

    pub(crate) async fn trust_private_proxies_raw(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'trust_private_proxies'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Stores whether private/loopback reverse proxies (`127.0.0.0/8`, `10.0.0.0/8`,
    /// `172.16.0.0/12`, `192.168.0.0/16`, `::1/128`, `fc00::/7`) are trusted by default.
    ///
    /// Invalidates the access-IP resolver cache after commit in the same way as
    /// [`Self::set_trusted_proxy_cidrs_json`].
    pub async fn set_trust_private_proxies(&self, enabled: bool) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('trust_private_proxies', ?)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value, updated_at = unixepoch()",
        )
        .bind(if enabled { "1" } else { "0" })
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.access_changes.invalidate_trusted_proxy_cidrs();
        self.server_settings_cache
            .invalidate_key("trust_private_proxies");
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
        self.server_settings_cache
            .invalidate_key("new_user_permissions");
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

        if result.rows_affected() == 1 {
            self.server_settings_cache
                .invalidate_key("user_permission_presets");
            Ok(true)
        } else {
            Ok(false)
        }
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
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.server_settings_cache.invalidate();
        Ok(())
    }

    pub(crate) async fn server_name(&self) -> Result<Option<String>, StorageError> {
        self.cached_hot_server_setting("server_name").await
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
        .map_err(self.sqlx_err())?;
        self.server_settings_cache.invalidate_key("server_name");
        Ok(())
    }

    pub(crate) async fn public_base_url(&self) -> Result<Option<String>, StorageError> {
        self.cached_hot_server_setting("public_base_url").await
    }

    pub(crate) async fn set_public_base_url(
        &self,
        value: Option<&str>,
    ) -> Result<(), StorageError> {
        match value.map(str::trim).filter(|v| !v.is_empty()) {
            Some(url) => {
                self.query(
                    "INSERT INTO server_settings (key, value)
                     VALUES ('public_base_url', ?)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = unixepoch()",
                )
                .bind(url)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            }
            None => {
                self.query("DELETE FROM server_settings WHERE key = 'public_base_url'")
                    .execute(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?;
            }
        }
        self.server_settings_cache.invalidate_key("public_base_url");
        Ok(())
    }

    pub(crate) async fn media_strategy_settings(&self) -> Result<Option<String>, StorageError> {
        self.cached_hot_server_setting("media_strategy").await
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
        .map_err(self.sqlx_err())?;
        self.server_settings_cache.invalidate_key("transcoding");
        Ok(())
    }

    pub(crate) async fn login_background_source(&self) -> Result<Option<String>, StorageError> {
        self.cached_hot_server_setting("login_background_source")
            .await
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

#[cfg(test)]
mod server_settings_cache_tests {
    use crate::storage::test_database;

    #[tokio::test]
    async fn hot_server_settings_cache_hits_with_zero_queries_and_invalidates_on_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        let peer = database.clone();

        // Cold reads populate the cache, including missing keys (`None`).
        assert_eq!(database.server_name().await?, None);
        assert_eq!(database.media_strategy_settings().await?, None);
        assert_eq!(database.login_background_source().await?, None);
        assert!(!database.cached_force_admin_library_order().await?);

        // Warm reads execute zero SQL queries.
        database.reset_query_count();
        assert_eq!(database.server_name().await?, None);
        assert_eq!(database.media_strategy_settings().await?, None);
        assert_eq!(database.login_background_source().await?, None);
        assert!(!database.cached_force_admin_library_order().await?);
        assert_eq!(
            database.query_count(),
            0,
            "warm hot server_settings reads must hit in-memory cache with zero SQL queries"
        );

        // Writing via `set_server_name` invalidates immediately across Database clones.
        peer.set_server_name("Living Room Lux").await?;
        assert_eq!(
            database.server_name().await?.as_deref(),
            Some("Living Room Lux")
        );
        database.reset_query_count();
        assert_eq!(
            database.server_name().await?.as_deref(),
            Some("Living Room Lux")
        );
        assert_eq!(database.query_count(), 0);

        // Writing via `set_server_settings` invalidates media_strategy, force_admin_library_order,
        // and login_background_source immediately.
        peer.set_server_settings(
            85,
            600_000_000,
            "{\"region\":\"US\"}",
            true,
            "RECENTLY_ADDED",
        )
        .await?;
        assert_eq!(
            database.media_strategy_settings().await?.as_deref(),
            Some("{\"region\":\"US\"}")
        );
        assert!(database.cached_force_admin_library_order().await?);
        assert_eq!(
            database.login_background_source().await?.as_deref(),
            Some("RECENTLY_ADDED")
        );

        // Batched `list_server_settings` reads all requested keys in a single SQL query.
        database.reset_query_count();
        let batched = database
            .list_server_settings(&[
                "server_name",
                "resume_played_percent",
                "resume_min_ticks",
                "media_strategy",
                "force_admin_library_order",
                "login_background_source",
                "nonexistent_key",
            ])
            .await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(
            batched.get("server_name").map(String::as_str),
            Some("Living Room Lux")
        );
        assert_eq!(
            batched.get("resume_played_percent").map(String::as_str),
            Some("85")
        );
        assert_eq!(
            batched.get("force_admin_library_order").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            batched.get("login_background_source").map(String::as_str),
            Some("RECENTLY_ADDED")
        );
        assert!(!batched.contains_key("nonexistent_key"));

        // Separate test databases must not share cached settings.
        let (_other_temp, other_database) = test_database().await?;
        assert_eq!(other_database.server_name().await?, None);
        assert!(!other_database.cached_force_admin_library_order().await?);

        database.close().await;
        other_database.close().await;
        Ok(())
    }
}
