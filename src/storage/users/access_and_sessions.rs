use super::*;
use crate::storage::NewUserActivityEvent;
use crate::storage::sql_helpers::{DEFAULT_SQL_IN_CHUNK_SIZE, SqlWhereBuilder};

impl Database {
    pub(crate) async fn insert_user_activity_event(
        &self,
        event: NewUserActivityEvent<'_>,
    ) -> Result<String, StorageError> {
        let metadata = serde_json::from_str::<serde_json::Value>(event.metadata_json)
            .map(crate::observability::logs::redact_sensitive_log_values)
            .unwrap_or_else(|_| serde_json::json!({ "invalid": true }));
        let metadata_json = serde_json::to_string(&metadata)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        let event_id = Uuid::now_v7().to_string();

        self.query(
            "INSERT INTO user_activity_events (
                 id, user_id, actor_user_id, event_type, target_type, target_id, metadata_json
             ) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&event_id)
        .bind(event.user_id)
        .bind(event.actor_user_id)
        .bind(event.event_type)
        .bind(event.target_type)
        .bind(event.target_id)
        .bind(metadata_json)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;

        Ok(event_id)
    }

    pub(crate) async fn upsert_user_device(
        &self,
        observation: NewUserDeviceObservation<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_devices (
                 user_id, device_id, device_name, device_type, client_name,
                 client_version, first_seen_at, last_seen_at, last_remote_ip
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(user_id, device_id) DO UPDATE SET
                 first_seen_at = CASE
                     WHEN excluded.first_seen_at < user_devices.first_seen_at
                     THEN excluded.first_seen_at ELSE user_devices.first_seen_at END,
                 device_name = CASE
                     WHEN excluded.last_seen_at >= user_devices.last_seen_at
                     THEN COALESCE(NULLIF(excluded.device_name, ''), user_devices.device_name)
                     ELSE user_devices.device_name END,
                 device_type = CASE
                     WHEN excluded.last_seen_at >= user_devices.last_seen_at
                     THEN COALESCE(NULLIF(excluded.device_type, ''), user_devices.device_type)
                     ELSE user_devices.device_type END,
                 client_name = CASE
                     WHEN excluded.last_seen_at >= user_devices.last_seen_at
                     THEN excluded.client_name ELSE user_devices.client_name END,
                 client_version = CASE
                     WHEN excluded.last_seen_at >= user_devices.last_seen_at
                     THEN COALESCE(NULLIF(excluded.client_version, ''), user_devices.client_version)
                     ELSE user_devices.client_version END,
                 last_seen_at = CASE
                     WHEN excluded.last_seen_at > user_devices.last_seen_at
                     THEN excluded.last_seen_at ELSE user_devices.last_seen_at END,
                 last_remote_ip = CASE
                     WHEN excluded.last_seen_at >= user_devices.last_seen_at
                     THEN COALESCE(NULLIF(excluded.last_remote_ip, ''), user_devices.last_remote_ip)
                     ELSE user_devices.last_remote_ip END",
        )
        .bind(observation.user_id)
        .bind(observation.device_id)
        .bind(observation.device_name)
        .bind(observation.device_type)
        .bind(observation.client_name)
        .bind(observation.client_version)
        .bind(observation.seen_at)
        .bind(observation.seen_at)
        .bind(observation.last_remote_ip)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn list_user_devices_page(
        &self,
        query: UserDevicePageQuery<'_>,
    ) -> Result<(Vec<StoredUserDevice>, i64), StorageError> {
        let total_count = self
            .query_scalar::<i64>(
                "SELECT COUNT(*) AS total_count FROM user_devices WHERE user_id = ?",
            )
            .bind(query.user_id)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        let rows = self
            .query_as::<UserDeviceRow>(
                "SELECT ud.device_id, ud.device_name, ud.device_type, ud.client_name,
                        ud.client_version, ud.first_seen_at, ud.last_seen_at,
                        ud.last_remote_ip,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM web_sessions ws
                            WHERE ws.user_id = ud.user_id
                              AND ws.device_id = ud.device_id
                              AND ws.revoked_at IS NULL
                              AND ws.expires_at > ?
                        ) OR EXISTS (
                            SELECT 1 FROM access_tokens at
                            WHERE at.user_id = ud.user_id
                              AND at.device_id = ud.device_id
                              AND at.revoked_at IS NULL
                              AND at.scope = 'FULL'
                        ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END AS has_active_login
                 FROM user_devices ud
                 WHERE ud.user_id = ?
                 ORDER BY ud.last_seen_at DESC, ud.device_id ASC
                 LIMIT ? OFFSET ?",
            )
            .bind(current_unix_timestamp())
            .bind(query.user_id)
            .bind(query.limit.clamp(1, 100))
            .bind(query.offset.max(0))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let devices = rows.into_iter().map(UserDeviceRow::into_device).collect();

        Ok((devices, total_count))
    }

    pub(crate) async fn list_all_devices_page(
        &self,
        user_id_filter: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredAdminDevice>, i64), StorageError> {
        let limit = limit.clamp(1, 200);
        let offset = offset.max(0);
        let total_count = match user_id_filter {
            Some(user_id) => self
                .query_scalar::<i64>(
                    "SELECT COUNT(*) AS total_count FROM user_devices WHERE user_id = ?",
                )
                .bind(user_id)
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?,
            None => self
                .query_scalar::<i64>("SELECT COUNT(*) AS total_count FROM user_devices")
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?,
        };
        let rows = match user_id_filter {
            Some(user_id) => self
                .query_as::<AdminDeviceRow>(
                    "SELECT ud.device_id, ud.user_id,
                            COALESCE(NULLIF(u.display_name, ''), u.username_normalized) AS user_display_name,
                            ud.device_name, ud.client_name,
                            ud.client_version, ud.last_seen_at
                     FROM user_devices ud
                     JOIN users u ON u.id = ud.user_id
                     WHERE ud.user_id = ?
                     ORDER BY ud.last_seen_at DESC, ud.device_id ASC, ud.user_id ASC
                     LIMIT ? OFFSET ?",
                )
                .bind(user_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?,
            None => self
                .query_as::<AdminDeviceRow>(
                    "SELECT ud.device_id, ud.user_id,
                            COALESCE(NULLIF(u.display_name, ''), u.username_normalized) AS user_display_name,
                            ud.device_name, ud.client_name,
                            ud.client_version, ud.last_seen_at
                     FROM user_devices ud
                     JOIN users u ON u.id = ud.user_id
                     ORDER BY ud.last_seen_at DESC, ud.device_id ASC, ud.user_id ASC
                     LIMIT ? OFFSET ?",
                )
                .bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?,
        };
        Ok((
            rows.into_iter().map(AdminDeviceRow::into_device).collect(),
            total_count,
        ))
    }

    pub(crate) async fn find_admin_device_by_id(
        &self,
        device_id: &str,
    ) -> Result<Option<StoredAdminDevice>, StorageError> {
        self.query_as::<AdminDeviceRow>(
            "SELECT ud.device_id, ud.user_id,
                    COALESCE(NULLIF(u.display_name, ''), u.username_normalized) AS user_display_name,
                    ud.device_name, ud.client_name,
                    ud.client_version, ud.last_seen_at
             FROM user_devices ud
             JOIN users u ON u.id = ud.user_id
             WHERE ud.device_id = ?
             ORDER BY ud.last_seen_at DESC, ud.user_id ASC
             LIMIT 1",
        )
        .bind(device_id)
        .fetch_optional(self.read_pool())
        .await
        .map(|row| row.map(AdminDeviceRow::into_device))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_device_and_revoke_tokens(
        &self,
        device_id: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let revoked_tokens = self
            .query(
                "UPDATE access_tokens
                 SET revoked_at = unixepoch(), updated_at = unixepoch()
                 WHERE device_id = ? AND revoked_at IS NULL",
            )
            .bind(device_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        let revoked_sessions = self
            .query(
                "UPDATE web_sessions
                 SET revoked_at = unixepoch(), updated_at = unixepoch()
                 WHERE device_id = ? AND revoked_at IS NULL",
            )
            .bind(device_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        let deleted_devices = self
            .query("DELETE FROM user_devices WHERE device_id = ?")
            .bind(device_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        transaction.commit().await.map_err(self.sqlx_err())?;
        if revoked_tokens > 0 || revoked_sessions > 0 || deleted_devices > 0 {
            self.auth_cache().invalidate_credentials();
            if revoked_sessions > 0 {
                self.auth_cache().invalidate_users();
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) async fn insert_user_access_blacklist_rule(
        &self,
        rule: NewUserAccessBlacklistRule<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_access_blacklist_rules (
                 id, user_id, rule_type, match_value, is_enabled, created_by,
                 created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(rule.id)
        .bind(rule.user_id)
        .bind(rule.rule_type)
        .bind(rule.match_value)
        .bind(database_flag(rule.is_enabled))
        .bind(rule.created_by)
        .bind(rule.created_at)
        .bind(rule.created_at)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        // Global rules are rows with a NULL user_id, so this also covers "the rule applies to
        // everyone" cases. Rule changes decide blacklist outcomes, never a cached value.
        self.auth_cache().invalidate_rules();
        Ok(())
    }

    pub(crate) async fn list_user_access_blacklist_rules_page(
        &self,
        query: UserAccessBlacklistRulePageQuery<'_>,
    ) -> Result<(Vec<StoredUserAccessBlacklistRule>, i64), StorageError> {
        let (where_clause, user_id) = match query.scope {
            UserAccessBlacklistRuleScope::Global => ("user_id IS NULL", None),
            UserAccessBlacklistRuleScope::User(user_id) => ("user_id = ?", Some(user_id)),
        };
        let count_sql = format!(
            "SELECT COUNT(*) AS total_count FROM user_access_blacklist_rules WHERE {where_clause}"
        );
        let mut count_query = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_sql));
        if let Some(user_id) = user_id {
            count_query = count_query.bind(user_id);
        }
        let total_count = count_query
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        let page_sql = format!(
            "SELECT id, user_id, rule_type, match_value, is_enabled, created_by,
                    created_at, updated_at
             FROM user_access_blacklist_rules WHERE {where_clause}
             ORDER BY created_at DESC, id ASC
             LIMIT ? OFFSET ?"
        );
        let mut page_query =
            self.query_as::<UserAccessBlacklistRuleRow>(sqlx::AssertSqlSafe(page_sql));
        if let Some(user_id) = user_id {
            page_query = page_query.bind(user_id);
        }
        let rows = page_query
            .bind(query.limit.clamp(1, 100))
            .bind(query.offset.max(0))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let rules = rows
            .into_iter()
            .map(UserAccessBlacklistRuleRow::into_rule)
            .collect();
        Ok((rules, total_count))
    }

    pub(crate) async fn find_user_access_blacklist_rule(
        &self,
        scope: UserAccessBlacklistRuleScope<'_>,
        rule_id: &str,
    ) -> Result<Option<StoredUserAccessBlacklistRule>, StorageError> {
        let (where_clause, user_id) = match scope {
            UserAccessBlacklistRuleScope::Global => ("user_id IS NULL", None),
            UserAccessBlacklistRuleScope::User(user_id) => ("user_id = ?", Some(user_id)),
        };
        let sql = format!(
            "SELECT id, user_id, rule_type, match_value, is_enabled, created_by,
                    created_at, updated_at
             FROM user_access_blacklist_rules WHERE id = ? AND {where_clause}"
        );
        let mut query = self
            .query_as::<UserAccessBlacklistRuleRow>(sqlx::AssertSqlSafe(sql))
            .bind(rule_id);
        if let Some(user_id) = user_id {
            query = query.bind(user_id);
        }
        query
            .fetch_optional(self.read_pool())
            .await
            .map(|row| row.map(UserAccessBlacklistRuleRow::into_rule))
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn user_access_blacklist_matches(
        &self,
        query: UserAccessBlacklistRuleMatchQuery<'_>,
    ) -> Result<bool, StorageError> {
        if query.device_id.is_none() && query.client_name.is_none() {
            return Ok(false);
        }
        self.query_scalar::<i64>(
            // A bare EXISTS returns BOOLEAN on PostgreSQL, but INTEGER on SQLite.
            "SELECT CAST(CASE WHEN EXISTS (
                 SELECT 1
                 FROM user_access_blacklist_rules
                 WHERE is_enabled = 1
                   AND (user_id IS NULL OR user_id = ?)
                   AND (
                       (rule_type = 'DEVICE' AND ? IS NOT NULL AND match_value = ?)
                       OR (rule_type = 'CLIENT' AND ? IS NOT NULL AND match_value = ?)
                   )
             ) THEN 1 ELSE 0 END AS BIGINT) AS matched",
        )
        .bind(query.user_id)
        .bind(query.device_id)
        .bind(query.device_id)
        .bind(query.client_name)
        .bind(query.client_name)
        .fetch_one(self.read_pool())
        .await
        .map(|matched: i64| matched != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn active_user_access_device_client_blacklist_rules(
        &self,
        user_id: &str,
    ) -> Result<(bool, bool), StorageError> {
        self.query_as::<AccessBlacklistRulePresenceRow>(
            "SELECT
                 CAST(CASE WHEN EXISTS (
                     SELECT 1 FROM user_access_blacklist_rules
                     WHERE is_enabled = 1
                       AND rule_type = 'DEVICE'
                       AND (user_id IS NULL OR user_id = ?)
                 ) THEN 1 ELSE 0 END AS BIGINT) AS has_device_rules,
                 CAST(CASE WHEN EXISTS (
                     SELECT 1 FROM user_access_blacklist_rules
                     WHERE is_enabled = 1
                       AND rule_type = 'CLIENT'
                       AND (user_id IS NULL OR user_id = ?)
                 ) THEN 1 ELSE 0 END AS BIGINT) AS has_client_rules",
        )
        .bind(user_id)
        .bind(user_id)
        .fetch_one(self.read_pool())
        .await
        .map(|row| (row.has_device_rules != 0, row.has_client_rules != 0))
        .map_err(self.sqlx_err())
    }

    // Loads at most 201 active global and user IP rules so callers can fail closed
    // if the supported per-request evaluation bound is exceeded.
    pub(crate) async fn list_user_access_ip_blacklist_rule_values(
        &self,
        query: UserAccessBlacklistIpRuleQuery<'_>,
    ) -> Result<Vec<String>, StorageError> {
        let rows = self
            .query_scalar::<String>(
                "SELECT match_value
                 FROM user_access_blacklist_rules
                 WHERE is_enabled = 1
                   AND rule_type = 'IP_CIDR'
                   AND (user_id IS NULL OR user_id = ?)
                 ORDER BY CASE WHEN user_id IS NULL THEN 0 ELSE 1 END,
                          created_at ASC, id ASC
                 LIMIT ?",
            )
            .bind(query.user_id)
            .bind(query.limit.clamp(1, 201))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows)
    }

    /// Evaluates both `IP_CIDR` rule extraction (bounded at `ip_limit` so over-limit sets fail
    /// closed) and `DEVICE`/`CLIENT` `EXISTS` matching in a single round-trip.
    pub(crate) async fn evaluate_user_access_blacklist_snapshot(
        &self,
        user_id: &str,
        device_id: Option<&str>,
        client_name: Option<&str>,
        ip_limit: i64,
    ) -> Result<(Vec<String>, bool), StorageError> {
        let rows: Vec<(String, String)> = self
            .query_as(
                "SELECT rule_type, match_value
                 FROM (
                     SELECT 'IP_CIDR' AS rule_type, match_value
                     FROM user_access_blacklist_rules
                     WHERE is_enabled = 1
                       AND rule_type = 'IP_CIDR'
                       AND (user_id IS NULL OR user_id = ?)
                     ORDER BY CASE WHEN user_id IS NULL THEN 0 ELSE 1 END,
                              created_at ASC, id ASC
                     LIMIT ?
                 ) AS ip_rules
                 UNION ALL
                 SELECT 'MATCH' AS rule_type, '' AS match_value
                 FROM (SELECT 1) AS single_row
                 WHERE (? IS NOT NULL OR ? IS NOT NULL)
                   AND EXISTS (
                       SELECT 1
                       FROM user_access_blacklist_rules
                       WHERE is_enabled = 1
                         AND (user_id IS NULL OR user_id = ?)
                         AND (
                             (rule_type = 'DEVICE' AND ? IS NOT NULL AND match_value = ?)
                             OR (rule_type = 'CLIENT' AND ? IS NOT NULL AND match_value = ?)
                         )
                   )",
            )
            .bind(user_id)
            .bind(ip_limit.clamp(1, 201))
            .bind(device_id)
            .bind(client_name)
            .bind(user_id)
            .bind(device_id)
            .bind(device_id)
            .bind(client_name)
            .bind(client_name)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let mut ip_rules = Vec::new();
        let mut device_or_client_matched = false;
        for (rule_type, match_value) in rows {
            if rule_type == "MATCH" {
                device_or_client_matched = true;
            } else {
                ip_rules.push(match_value);
            }
        }
        Ok((ip_rules, device_or_client_matched))
    }

    pub(crate) async fn set_user_access_blacklist_rule_enabled(
        &self,
        scope: UserAccessBlacklistRuleScope<'_>,
        rule_id: &str,
        is_enabled: bool,
    ) -> Result<bool, StorageError> {
        let (where_clause, user_id) = match scope {
            UserAccessBlacklistRuleScope::Global => ("user_id IS NULL", None),
            UserAccessBlacklistRuleScope::User(user_id) => ("user_id = ?", Some(user_id)),
        };
        let sql = format!(
            "UPDATE user_access_blacklist_rules
             SET is_enabled = ?, updated_at = ?
             WHERE id = ? AND {where_clause}"
        );
        let mut update = self
            .query(sqlx::AssertSqlSafe(sql))
            .bind(database_flag(is_enabled))
            .bind(current_unix_timestamp())
            .bind(rule_id);
        if let Some(user_id) = user_id {
            update = update.bind(user_id);
        }
        let changed = update
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            > 0;
        if changed {
            self.auth_cache().invalidate_rules();
        }
        Ok(changed)
    }

    pub(crate) async fn delete_user_access_blacklist_rule(
        &self,
        scope: UserAccessBlacklistRuleScope<'_>,
        rule_id: &str,
    ) -> Result<bool, StorageError> {
        let (where_clause, user_id) = match scope {
            UserAccessBlacklistRuleScope::Global => ("user_id IS NULL", None),
            UserAccessBlacklistRuleScope::User(user_id) => ("user_id = ?", Some(user_id)),
        };
        let sql =
            format!("DELETE FROM user_access_blacklist_rules WHERE id = ? AND {where_clause}");
        let mut delete = self.query(sqlx::AssertSqlSafe(sql)).bind(rule_id);
        if let Some(user_id) = user_id {
            delete = delete.bind(user_id);
        }
        let deleted = delete
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            > 0;
        if deleted {
            self.auth_cache().invalidate_rules();
        }
        Ok(deleted)
    }

    pub(crate) async fn list_user_activity_events(
        &self,
        query: UserActivityEventQuery<'_>,
    ) -> Result<(Vec<StoredUserActivityEvent>, i64), StorageError> {
        let event_type = query
            .event_type
            .map(str::trim)
            .filter(|event_type| !event_type.is_empty());
        let mut where_builder = SqlWhereBuilder::new();
        where_builder
            .push("user_id = ?")
            .push_if(event_type.is_some(), "event_type = ?")
            .push_if(query.from_at.is_some(), "occurred_at >= ?")
            .push_if(query.to_at.is_some(), "occurred_at <= ?");
        let where_clause = where_builder.to_where_clause();

        let count_sql =
            format!("SELECT COUNT(*) AS total_count FROM user_activity_events{where_clause}");
        let mut count_query = self
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql))
            .bind(query.user_id);
        if let Some(event_type) = event_type {
            count_query = count_query.bind(event_type);
        }
        if let Some(from_at) = query.from_at {
            count_query = count_query.bind(from_at);
        }
        if let Some(to_at) = query.to_at {
            count_query = count_query.bind(to_at);
        }
        let total_count = count_query
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        let page_sql = format!(
            "SELECT id, user_id, actor_user_id, event_type, target_type, target_id,
                    metadata_json, occurred_at
             FROM user_activity_events{where_clause}
             ORDER BY occurred_at DESC, id DESC
             LIMIT ? OFFSET ?"
        );
        let mut page_query = self
            .query_as_dynamic::<StoredUserActivityEvent>(sqlx::AssertSqlSafe(page_sql))
            .bind(query.user_id);
        if let Some(event_type) = event_type {
            page_query = page_query.bind(event_type);
        }
        if let Some(from_at) = query.from_at {
            page_query = page_query.bind(from_at);
        }
        if let Some(to_at) = query.to_at {
            page_query = page_query.bind(to_at);
        }
        let events = page_query
            .bind(query.limit.clamp(1, 100))
            .bind(query.offset.max(0))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok((events, total_count))
    }

    pub(crate) async fn delete_user_activity_events_before(
        &self,
        occurred_before: i64,
        limit: i64,
    ) -> Result<u64, StorageError> {
        if limit <= 0 {
            return Ok(0);
        }
        let limit = limit.min(USER_ACTIVITY_RETENTION_MAX_BATCH_SIZE);
        self.query(
            "DELETE FROM user_activity_events
             WHERE id IN (
                 SELECT id FROM user_activity_events
                 WHERE occurred_at < ?
                 ORDER BY occurred_at, id
                 LIMIT ?
             )",
        )
        .bind(occurred_before)
        .bind(limit)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected())
        .map_err(self.sqlx_err())
    }

    /// Dashboard feed: the newest logins and the newest playback events of the last
    /// [`DASHBOARD_ACTIVITY_WINDOW_SECONDS`] days.
    ///
    /// `LIMIT` bounds the returned rows; the scan is bounded by that fixed `occurred_at` window
    /// (and by the configured retention, which is at most 3650 days). Without the lower bound a
    /// category that has few or no rows in the window would still walk the entire retention index
    /// every 15 seconds. With it, each query is a range `SEARCH` on
    /// `idx_user_activity_events_retention (occurred_at, id)`; a category without rows in the
    /// window still reads the window's rows, but that count is bounded.
    /// `AUTH_LOGIN_FAILED` stays out of the feed.
    pub(crate) async fn list_activity_events(
        &self,
        limit: i64,
    ) -> Result<Vec<StoredActivityEvent>, StorageError> {
        let category_limit = (limit / 2).max(1);
        let window_start =
            current_unix_timestamp().saturating_sub(DASHBOARD_ACTIVITY_WINDOW_SECONDS);
        let login_rows = self
            .query_as::<StoredUserActivityEvent>(sqlx::AssertSqlSafe(ACTIVITY_FEED_LOGIN_SQL))
            .bind(window_start)
            .bind(category_limit)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let playback_rows = self
            .query_as::<StoredUserActivityEvent>(sqlx::AssertSqlSafe(ACTIVITY_FEED_PLAYBACK_SQL))
            .bind(window_start)
            .bind(category_limit)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let rows = login_rows
            .into_iter()
            .chain(playback_rows)
            .collect::<Vec<_>>();
        let username_keys = rows
            .iter()
            .map(|row| {
                row.actor_user_id
                    .clone()
                    .unwrap_or_else(|| row.user_id.clone())
            })
            .collect::<Vec<_>>();
        let usernames = self.list_usernames_by_ids(&username_keys).await?;
        let item_ids = rows
            .iter()
            .filter_map(|row| row.target_id.clone())
            .collect::<Vec<_>>();
        let item_titles = self.list_media_item_titles_by_ids(&item_ids).await?;
        let mut events = rows
            .into_iter()
            .map(|row| {
                let username_key = row.actor_user_id.as_deref().unwrap_or(&row.user_id);
                StoredActivityEvent {
                    actor_username: usernames.get(username_key).cloned(),
                    target_title: row
                        .target_id
                        .as_deref()
                        .and_then(|item_id| item_titles.get(item_id))
                        .cloned(),
                    id: row.id,
                    actor_user_id: row.actor_user_id,
                    event_type: row.event_type,
                    target_type: row.target_type,
                    target_id: row.target_id,
                    metadata_json: row.metadata_json,
                    created_at: row.occurred_at,
                }
            })
            .collect::<Vec<_>>();
        events.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        let mut seen_ids = HashSet::with_capacity(events.len());
        events.retain(|event| seen_ids.insert(event.id.clone()));
        events.truncate(usize::try_from(limit.max(0)).unwrap_or(usize::MAX));
        Ok(events)
    }

    async fn list_usernames_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, String>, StorageError> {
        let user_ids = user_ids
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let rows = self
            .fetch_all_by_chunked_ids::<UserIdUsernameRow, _>(
                &user_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT id, username_normalized FROM users WHERE id IN ({placeholders})"
                    )
                },
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.id, row.username_normalized))
            .collect())
    }

    async fn list_media_item_titles_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, String>, StorageError> {
        let item_ids = item_ids
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let rows = self
            .fetch_all_by_chunked_ids::<(String, String), _>(
                &item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!("SELECT id, title FROM media_items WHERE id IN ({placeholders})")
                },
            )
            .await?;
        Ok(rows.into_iter().collect())
    }

    /// Resolves an Emby access token to its user and its device identity in one JOIN.
    ///
    /// The device columns belong to the same `access_tokens` row as the credential, so a single
    /// query replaces the two lookups the resolver used to issue (token to user, then token to
    /// device). Playback-scoped tokens only resolve when `allow_playback_scope` is set.
    pub(crate) async fn find_route_token_principal(
        &self,
        token_hash: &[u8],
        allow_playback_scope: bool,
    ) -> Result<Option<StoredRouteTokenPrincipal>, StorageError> {
        let row = self
            .query(
                "SELECT u.id, u.username_normalized, u.display_name, u.password_hash,
                        u.has_password, u.is_disabled, u.disabled_reason, u.disabled_message,
                        u.disabled_at, u.is_admin, u.can_manage_server,
                        u.can_remote_access, u.can_download, u.email, u.email_verified_at,
                        u.deleted_at, u.deletion_purge_at, u.last_login_at,
                        COALESCE(
                            (SELECT MAX(COALESCE(at2.last_seen_at, at2.created_at))
                             FROM access_tokens at2 WHERE at2.user_id = u.id),
                            u.last_login_at
                        ) AS last_activity_at,
                        at.device_id AS token_device_id,
                        at.client_name AS token_client_name,
                        at.device_name AS token_device_name,
                        at.client_version AS token_client_version
                 FROM access_tokens at
                 JOIN users u ON u.id = at.user_id
                 WHERE at.token_hash = ? AND at.revoked_at IS NULL
                   AND (at.expires_at IS NULL OR at.expires_at > unixepoch())
                   AND (at.scope = 'FULL' OR CAST(? AS BIGINT) = 1)",
            )
            .bind(token_hash)
            .bind(i64::from(allow_playback_scope))
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let device = StoredAccessTokenDevice {
            device_id: row.try_get("token_device_id").map_err(self.sqlx_err())?,
            client_name: row.try_get("token_client_name").map_err(self.sqlx_err())?,
            device_name: row.try_get("token_device_name").map_err(self.sqlx_err())?,
            client_version: row
                .try_get("token_client_version")
                .map_err(self.sqlx_err())?,
        };
        let user = stored_user(row).map_err(self.sqlx_err())?;
        Ok(Some(StoredRouteTokenPrincipal { user, device }))
    }

    pub(crate) async fn create_playback_access_token(
        &self,
        token: NewPlaybackAccessToken<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name, device_name,
                client_version, scope, playback_session_id, expires_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, 'PLAYBACK', ?, ?)",
        )
        .bind(token.id)
        .bind(token.token_hash)
        .bind(token.user_id)
        .bind(token.device_id)
        .bind(token.client_name)
        .bind(token.device_name)
        .bind(token.client_version)
        .bind(token.playback_session_id)
        .bind(token.expires_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    /// Revokes every playback token issued for a playback session.
    pub(crate) async fn revoke_playback_access_tokens(
        &self,
        playback_session_id: &str,
    ) -> Result<u64, StorageError> {
        let revoked = self
            .query(
                "UPDATE access_tokens
                 SET revoked_at = unixepoch(), updated_at = unixepoch()
                 WHERE playback_session_id = ? AND scope = 'PLAYBACK' AND revoked_at IS NULL",
            )
            .bind(playback_session_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        if revoked > 0 {
            // Stopping a playback session must end its token on the very next request.
            self.auth_cache().invalidate_credentials();
        }
        Ok(revoked)
    }

    pub(crate) async fn find_active_access_token_session_id(
        &self,
        user_id: &str,
        token_hash: &[u8],
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT id
             FROM access_tokens
             WHERE user_id = ? AND token_hash = ? AND revoked_at IS NULL AND scope = 'FULL'
               AND (expires_at IS NULL OR expires_at > unixepoch())
             LIMIT 1",
        )
        .bind(user_id)
        .bind(token_hash)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_access_token_device(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<StoredAccessTokenDevice>, StorageError> {
        self.query_as::<StoredAccessTokenDevice>(
            "SELECT device_id, client_name, device_name, client_version
             FROM access_tokens
             WHERE token_hash = ? AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > unixepoch())",
        )
        .bind(token_hash)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_user_emby_login_sessions_for_admin(
        &self,
        user_id: &str,
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<StoredEmbyLoginSessionSummary>, i64), StorageError> {
        let page_size = page_size.clamp(1, 100);
        let offset = offset.max(0);
        let total_count = self
            .query_scalar(
                "SELECT COUNT(*) FROM access_tokens
                 WHERE user_id = ? AND revoked_at IS NULL AND scope = 'FULL'",
            )
            .bind(user_id)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let sessions = self
            .query_as::<StoredEmbyLoginSessionSummary>(
                "SELECT id, device_id, device_name, device_type, client_name, client_version,
                        created_at, updated_at, last_seen_at
                 FROM access_tokens
                 WHERE user_id = ? AND revoked_at IS NULL AND scope = 'FULL'
                 ORDER BY COALESCE(last_seen_at, updated_at) DESC, id DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(user_id)
            .bind(page_size)
            .bind(offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok((sessions, total_count))
    }

    pub(crate) async fn revoke_user_emby_login_session_for_admin(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<bool, StorageError> {
        let revoked = self
            .query(
                "UPDATE access_tokens
                 SET revoked_at = unixepoch(), updated_at = unixepoch()
                 WHERE user_id = ? AND id = ? AND revoked_at IS NULL AND scope = 'FULL'",
            )
            .bind(user_id)
            .bind(session_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            > 0;
        if revoked {
            // Admin-side revocation must be visible to the next request, not only after the
            // principal cache TTL expired.
            self.auth_cache().invalidate_credentials();
            self.auth_cache().invalidate_users();
        }
        Ok(revoked)
    }

    pub(crate) async fn revoke_all_user_emby_login_sessions_for_admin(
        &self,
        user_id: &str,
    ) -> Result<u64, StorageError> {
        self.revoke_all_access_tokens_for_user(user_id).await
    }

    /// Revokes every active Emby access token of a user.
    pub(crate) async fn revoke_all_access_tokens_for_user(
        &self,
        user_id: &str,
    ) -> Result<u64, StorageError> {
        self.revoke_all_access_tokens_for_user_except(user_id, None)
            .await
    }

    /// Revokes every active Emby access token of a user except an optional kept token hash.
    pub(crate) async fn revoke_all_access_tokens_for_user_except(
        &self,
        user_id: &str,
        keep_token_hash: Option<&[u8]>,
    ) -> Result<u64, StorageError> {
        let statement = match keep_token_hash {
            Some(keep) => self
                .query(
                    "UPDATE access_tokens
                     SET revoked_at = unixepoch(), updated_at = unixepoch()
                     WHERE user_id = ? AND revoked_at IS NULL AND token_hash <> ?",
                )
                .bind(user_id)
                .bind(keep),
            None => self
                .query(
                    "UPDATE access_tokens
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
        let now = current_unix_timestamp();
        self.revoke_all_emby_direct_playback_tickets_for_user(user_id, now)
            .await?;
        if revoked > 0 {
            self.auth_cache().invalidate_credentials();
            self.auth_cache().invalidate_users();
        }
        Ok(revoked)
    }

    pub(crate) async fn set_user_library_access(
        &self,
        user_id: &str,
        library_id: &str,
        can_view: bool,
    ) -> Result<(), StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.query(
            "INSERT INTO user_library_access (user_id, library_id, can_view)
             VALUES (?, ?, ?)
             ON CONFLICT(user_id, library_id) DO UPDATE SET
                 can_view = excluded.can_view, updated_at = unixepoch()",
        )
        .bind(user_id)
        .bind(library_id)
        .bind(database_flag(can_view))
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE users
             SET library_access_mode = CASE WHEN EXISTS (
                 SELECT 1 FROM user_library_access
                 WHERE user_id = users.id AND can_view = 1
             ) THEN 'SELECTED' ELSE 'ALL' END
             WHERE id = ?",
        )
        .bind(user_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        Ok(())
    }

    pub(crate) async fn set_user_library_access_batch(
        &self,
        user_id: &str,
        updates: &[(String, bool)],
    ) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for chunk in updates.chunks(BATCH_INSERT_CHUNK_SIZE) {
            // The dynamic fragment is derived only from the bounded chunk length. Library IDs
            // and permissions remain bound values, so no external data can become SQL text.
            let placeholders = (0..chunk.len())
                .map(|_| "(?, ?, ?)")
                .collect::<Vec<_>>()
                .join(", ");
            let statement = sqlx::AssertSqlSafe(format!(
                "INSERT INTO user_library_access (user_id, library_id, can_view)
                 VALUES {placeholders}
                 ON CONFLICT(user_id, library_id) DO UPDATE SET
                     can_view = excluded.can_view, updated_at = unixepoch()
                 WHERE user_library_access.can_view <> excluded.can_view"
            ));
            let mut statement = self.query_dynamic(statement);
            for (library_id, can_view) in chunk {
                statement = statement
                    .bind(user_id)
                    .bind(library_id)
                    .bind(database_flag(*can_view));
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE users
             SET library_access_mode = CASE WHEN EXISTS (
                 SELECT 1 FROM user_library_access
                 WHERE user_id = users.id AND can_view = 1
             ) THEN 'SELECTED' ELSE 'ALL' END
             WHERE id = ?",
        )
        .bind(user_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        Ok(())
    }

    pub(crate) async fn user_library_access_mode(
        &self,
        user_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar("SELECT library_access_mode FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn replace_user_library_access_mode(
        &self,
        user_id: &str,
        mode: &str,
        library_ids: &[String],
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let updated = self
            .query(
                "UPDATE users SET library_access_mode = ?, updated_at = unixepoch()
                 WHERE id = ? AND deleted_at IS NULL",
            )
            .bind(mode)
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if updated.rows_affected() == 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        self.query("DELETE FROM user_library_access WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if mode == "SELECTED" {
            for library_id in library_ids {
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
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        Ok(true)
    }

    /// Single-library variant of [`Self::list_accessible_library_ids`].
    ///
    /// The access layer resolves the whole per-user context once per cache window, so only the
    /// storage tests exercise this predicate today.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn has_user_library_access(
        &self,
        user_id: &str,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM libraries
                WHERE id = ? AND is_enabled = 1 AND deletion_state = 'ACTIVE'
            ) AND EXISTS(
                SELECT 1 FROM users access_user
                WHERE access_user.id = ?
                  AND (
                      access_user.library_access_mode = 'ALL'
                      OR (access_user.library_access_mode = 'SELECTED' AND EXISTS (
                          SELECT 1 FROM user_library_access allowed_library
                          WHERE allowed_library.user_id = access_user.id
                            AND allowed_library.library_id = ?
                            AND allowed_library.can_view = 1
                      ))
                  )
            ) THEN 1 ELSE 0 END",
        )
        .bind(library_id)
        .bind(user_id)
        .bind(library_id)
        .fetch_one(self.read_pool())
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_accessible_library_ids(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        // The explicit mode decides whether enabled libraries or only positive selections are visible.
        self.query_scalar(
            "SELECT l.id
             FROM libraries l
             WHERE l.is_enabled = 1
               AND l.system_kind IS NULL
               AND l.deletion_state = 'ACTIVE'
               AND EXISTS (
                   SELECT 1 FROM users access_user
                   WHERE access_user.id = ?
                     AND (
                         access_user.library_access_mode = 'ALL'
                         OR (access_user.library_access_mode = 'SELECTED' AND EXISTS (
                             SELECT 1 FROM user_library_access allowed_library
                             WHERE allowed_library.user_id = access_user.id
                               AND allowed_library.library_id = l.id
                               AND allowed_library.can_view = 1
                         ))
                     )
               )
             ORDER BY l.name, l.id",
        )
        .bind(user_id)
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_selected_library_ids(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT ula.library_id
             FROM user_library_access ula
             JOIN libraries l ON l.id = ula.library_id
             WHERE ula.user_id = ? AND ula.can_view = 1
               AND l.deletion_state = 'ACTIVE'
             ORDER BY l.name, l.id",
        )
        .bind(user_id)
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_enabled_library_ids(&self) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM libraries
             WHERE is_enabled = 1 AND system_kind IS NULL
               AND deletion_state = 'ACTIVE'
             ORDER BY name, id",
        )
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }
}

impl Database {
    /// Loads restriction and library-access state for several users with one query each.
    ///
    /// Used by list endpoints so reporting a user's policy does not become an N+1 query.
    pub(crate) async fn list_user_access_snapshots(
        &self,
        user_ids: &[String],
    ) -> Result<std::collections::HashMap<String, UserAccessSnapshot>, StorageError> {
        let mut snapshots = std::collections::HashMap::new();
        for row in self
            .fetch_all_by_chunked_ids::<UserLibraryAccessModeRow, _>(
                user_ids,
                200,
                |placeholders| {
                    format!(
                        "SELECT id, library_access_mode FROM users WHERE id IN ({placeholders})"
                    )
                },
            )
            .await?
        {
            snapshots.insert(
                row.id,
                UserAccessSnapshot {
                    library_access_mode: row
                        .library_access_mode
                        .unwrap_or_else(|| "ALL".to_owned()),
                    library_ids: Vec::new(),
                    restrictions: None,
                },
            );
        }

        for row in self
            .fetch_all_by_chunked_ids::<UserLibraryAccessRow, _>(user_ids, 200, |placeholders| {
                format!(
                    "SELECT user_id, library_id FROM user_library_access
                     WHERE user_id IN ({placeholders}) AND can_view = 1
                     ORDER BY user_id, library_id"
                )
            })
            .await?
        {
            if let Some(snapshot) = snapshots.get_mut(&row.user_id) {
                snapshot.library_ids.push(row.library_id);
            }
        }

        let mut restrictions_by_user =
            std::collections::HashMap::<String, UserContentRestrictions>::new();
        for row in self
            .fetch_all_by_chunked_ids::<UserContentRestrictionTagRow, _>(
                user_ids,
                200,
                |placeholders| {
                    format!(
                        "SELECT restrictions.user_id, restrictions.rating_system,
                                restrictions.maximum_rating, restrictions.allow_unrated,
                                restrictions.version, restrictions.updated_at,
                                tags.tag_kind, tags.tag
                         FROM user_content_restrictions restrictions
                         LEFT JOIN user_content_restriction_tags tags
                           ON tags.user_id = restrictions.user_id
                         WHERE restrictions.user_id IN ({placeholders})
                         ORDER BY restrictions.user_id, tags.tag_kind, tags.tag"
                    )
                },
            )
            .await?
        {
            row.merge_into(&mut restrictions_by_user)?;
        }
        for (user_id, restrictions) in restrictions_by_user {
            if let Some(snapshot) = snapshots.get_mut(&user_id) {
                snapshot.restrictions = Some(restrictions);
            }
        }
        Ok(snapshots)
    }
}

#[cfg(test)]
impl Database {
    /// All enabled access rules that apply to `user_id` (including global rules), in one query.
    ///
    /// Callers evaluate the rule types themselves so one round trip covers the IP, device and
    /// client checks that would otherwise each query this table.
    pub(crate) async fn user_access_blacklist_rules_for_user(
        &self,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<(String, String)>, StorageError> {
        let rows = self
            .query_as::<UserAccessBlacklistRuleValueRow>(
                "SELECT rule_type, match_value
                 FROM user_access_blacklist_rules
                 WHERE is_enabled = 1 AND (user_id IS NULL OR user_id = ?)
                 ORDER BY rule_type, match_value
                 LIMIT ?",
            )
            .bind(user_id)
            .bind(limit.clamp(1, 1000))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(|row| (row.rule_type, row.match_value))
            .collect())
    }
}
