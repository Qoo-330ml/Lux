//! Notification storage domain: webhook destinations, notification events and the delivery queue.
//!
//! The methods live on [`NotificationsRepo`] rather than on `Database` so the whole notification
//! surface is reachable only through [`Database::notifications`]. Keep this module free of other
//! domains' helpers: it is the pilot for splitting `Database` by domain.

use super::{
    Database, MAX_BACKGROUND_PAGE_SIZE, NewNotificationDestination, NewNotificationEvent,
    StorageError, StoredNotificationDelivery, StoredNotificationDestination,
    UpdateNotificationDestination, database_flag, stored_notification_delivery,
    stored_notification_destination,
};
use uuid::Uuid;

// Three bind parameters per delivery keep each statement below SQLite's conservative limit.
const MAX_NOTIFICATION_DELIVERY_INSERT_BATCH_SIZE: usize = 100;

const NOTIFICATION_DELIVERIES_LIST_ALL_SQL: &str =
    "SELECT d.id, d.event_id, d.destination_id, d.status, d.attempt_count,
            d.next_attempt_at, d.claimed_until, d.last_http_status, d.last_error,
            d.delivered_at, d.created_at, d.updated_at,
            e.event_type, e.schema_version, e.occurred_at, e.payload_json,
            n.name, n.url, n.allow_private_network,
            n.provider_plugin_id, n.provider_config_json
     FROM notification_deliveries d
     JOIN notification_events e ON e.id = d.event_id
     JOIN notification_destinations n ON n.id = d.destination_id
     ORDER BY d.created_at DESC, d.id DESC
     LIMIT ? OFFSET ?";

const NOTIFICATION_DELIVERIES_LIST_BY_STATUS_SQL: &str =
    "SELECT d.id, d.event_id, d.destination_id, d.status, d.attempt_count,
            d.next_attempt_at, d.claimed_until, d.last_http_status, d.last_error,
            d.delivered_at, d.created_at, d.updated_at,
            e.event_type, e.schema_version, e.occurred_at, e.payload_json,
            n.name, n.url, n.allow_private_network,
            n.provider_plugin_id, n.provider_config_json
     FROM notification_deliveries d
     JOIN notification_events e ON e.id = d.event_id
     JOIN notification_destinations n ON n.id = d.destination_id
     WHERE d.status = ?
     ORDER BY d.created_at DESC, d.id DESC
     LIMIT ? OFFSET ?";

const NOTIFICATION_DELIVERIES_LIST_BY_DESTINATION_SQL: &str =
    "SELECT d.id, d.event_id, d.destination_id, d.status, d.attempt_count,
            d.next_attempt_at, d.claimed_until, d.last_http_status, d.last_error,
            d.delivered_at, d.created_at, d.updated_at,
            e.event_type, e.schema_version, e.occurred_at, e.payload_json,
            n.name, n.url, n.allow_private_network,
            n.provider_plugin_id, n.provider_config_json
     FROM notification_deliveries d
     JOIN notification_events e ON e.id = d.event_id
     JOIN notification_destinations n ON n.id = d.destination_id
     WHERE d.destination_id = ?
     ORDER BY d.created_at DESC, d.id DESC
     LIMIT ? OFFSET ?";

const NOTIFICATION_DELIVERIES_LIST_BY_STATUS_AND_DESTINATION_SQL: &str =
    "SELECT d.id, d.event_id, d.destination_id, d.status, d.attempt_count,
            d.next_attempt_at, d.claimed_until, d.last_http_status, d.last_error,
            d.delivered_at, d.created_at, d.updated_at,
            e.event_type, e.schema_version, e.occurred_at, e.payload_json,
            n.name, n.url, n.allow_private_network,
            n.provider_plugin_id, n.provider_config_json
     FROM notification_deliveries d
     JOIN notification_events e ON e.id = d.event_id
     JOIN notification_destinations n ON n.id = d.destination_id
     WHERE d.status = ? AND d.destination_id = ?
     ORDER BY d.created_at DESC, d.id DESC
     LIMIT ? OFFSET ?";

const NOTIFICATION_DELIVERIES_COUNT_ALL_SQL: &str =
    "SELECT COUNT(*) FROM notification_deliveries d";

const NOTIFICATION_DELIVERIES_COUNT_BY_STATUS_SQL: &str =
    "SELECT COUNT(*) FROM notification_deliveries d WHERE d.status = ?";

const NOTIFICATION_DELIVERIES_COUNT_BY_DESTINATION_SQL: &str =
    "SELECT COUNT(*) FROM notification_deliveries d WHERE d.destination_id = ?";

const NOTIFICATION_DELIVERIES_COUNT_BY_STATUS_AND_DESTINATION_SQL: &str =
    "SELECT COUNT(*) FROM notification_deliveries d WHERE d.status = ? AND d.destination_id = ?";

/// Borrowed view of the notification tables.
///
/// The repo holds a shared borrow of `Database` and issues statements through the same helpers as
/// every other storage domain, so it cannot outlive the pool owner and needs no cloning.
pub(crate) struct NotificationsRepo<'a> {
    db: &'a Database,
}

impl Database {
    /// Borrows the notification storage domain.
    pub(crate) fn notifications(&self) -> NotificationsRepo<'_> {
        NotificationsRepo { db: self }
    }
}

impl NotificationsRepo<'_> {
    pub(crate) async fn create_notification_destination(
        &self,
        destination: NewNotificationDestination<'_>,
    ) -> Result<(), StorageError> {
        self.db
            .query(
                "INSERT INTO notification_destinations (
                id, name, url, enabled, allow_private_network, event_types_json, payload_format,
                provider_plugin_id, provider_config_json
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(destination.id)
            .bind(destination.name)
            .bind(destination.url)
            .bind(database_flag(destination.enabled))
            .bind(database_flag(destination.allow_private_network))
            .bind(destination.event_types_json)
            .bind(destination.payload_format)
            .bind(destination.provider_plugin_id)
            .bind(destination.provider_config_json)
            .execute(&self.db.pool)
            .await
            .map(|_| ())
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn find_notification_destination(
        &self,
        id: &str,
    ) -> Result<Option<StoredNotificationDestination>, StorageError> {
        self.db.query(
            "SELECT id, name, url, enabled, allow_private_network, event_types_json, payload_format,
                    provider_plugin_id, provider_config_json, created_at, updated_at
             FROM notification_destinations WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(self.db.sqlx_err())?
        .map(stored_notification_destination)
        .transpose()
        .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn list_notification_destinations(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredNotificationDestination>, StorageError> {
        self.db.query(
            "SELECT id, name, url, enabled, allow_private_network, event_types_json, payload_format,
                    provider_plugin_id, provider_config_json, created_at, updated_at
             FROM notification_destinations
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.db.pool)
        .await
        .map_err(self.db.sqlx_err())?
        .into_iter()
        .map(stored_notification_destination)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn list_enabled_notification_destinations(
        &self,
    ) -> Result<Vec<StoredNotificationDestination>, StorageError> {
        self.db.query(
            "SELECT id, name, url, enabled, allow_private_network, event_types_json, payload_format,
                    provider_plugin_id, provider_config_json, created_at, updated_at
             FROM notification_destinations
             WHERE enabled = 1
             ORDER BY id LIMIT 1000",
        )
        .fetch_all(&self.db.pool)
        .await
        .map_err(self.db.sqlx_err())?
        .into_iter()
        .map(stored_notification_destination)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.db.sqlx_err())
    }

    /// Partially updates a notification destination.
    ///
    /// `None` fields leave the existing column unchanged via `COALESCE(?, col)`, while
    /// `url: Some("")` explicitly clears an optional provider URL back to the empty string
    /// (`COALESCE('', url)` evaluates to `''` on both SQLite and PostgreSQL).
    pub(crate) async fn update_notification_destination(
        &self,
        id: &str,
        update: UpdateNotificationDestination<'_>,
    ) -> Result<bool, StorageError> {
        self.db
            .query(
                "UPDATE notification_destinations
             SET name = COALESCE(?, name),
                 url = COALESCE(?, url),
                 enabled = COALESCE(?, enabled),
                 allow_private_network = COALESCE(?, allow_private_network),
                 event_types_json = COALESCE(?, event_types_json),
                 payload_format = COALESCE(?, payload_format),
                 provider_plugin_id = COALESCE(?, provider_plugin_id),
                 provider_config_json = COALESCE(?, provider_config_json),
                 updated_at = unixepoch()
             WHERE id = ?",
            )
            .bind(update.name)
            .bind(update.url)
            .bind(update.enabled.map(database_flag))
            .bind(update.allow_private_network.map(database_flag))
            .bind(update.event_types_json)
            .bind(update.payload_format)
            .bind(update.provider_plugin_id)
            .bind(update.provider_config_json)
            .bind(id)
            .execute(&self.db.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn delete_notification_destination(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.db
            .query("DELETE FROM notification_destinations WHERE id = ?")
            .bind(id)
            .execute(&self.db.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn insert_notification_event_with_deliveries(
        &self,
        event: NewNotificationEvent<'_>,
        destination_ids: &[String],
    ) -> Result<bool, StorageError> {
        let mut transaction = self.db.pool.begin().await.map_err(self.db.sqlx_err())?;
        let inserted = self
            .db
            .query(
                "INSERT INTO notification_events (
                    id, event_type, schema_version, occurred_at, dedupe_key, payload_json
                 ) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT(dedupe_key) DO NOTHING",
            )
            .bind(event.id)
            .bind(event.event_type)
            .bind(event.schema_version)
            .bind(event.occurred_at)
            .bind(event.dedupe_key)
            .bind(event.payload_json)
            .execute(&mut *transaction)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.db.sqlx_err())?;
        if inserted {
            for batch in destination_ids.chunks(MAX_NOTIFICATION_DELIVERY_INSERT_BATCH_SIZE) {
                let mut sql = String::from(
                    "INSERT INTO notification_deliveries (
                        id, event_id, destination_id, status
                     ) VALUES ",
                );
                let values = batch
                    .iter()
                    .map(|_| "(?, ?, ?, 'PENDING')")
                    .collect::<Vec<_>>()
                    .join(", ");
                sql.push_str(&values);
                sql.push_str(" ON CONFLICT(event_id, destination_id) DO NOTHING");

                let mut statement = self.db.query_dynamic(sqlx::AssertSqlSafe(sql));
                for destination_id in batch {
                    statement = statement
                        .bind(Uuid::now_v7().to_string())
                        .bind(event.id)
                        .bind(destination_id);
                }
                statement
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.db.sqlx_err())?;
            }
        }
        transaction.commit().await.map_err(self.db.sqlx_err())?;
        Ok(inserted)
    }

    pub(crate) async fn list_ready_notification_deliveries(
        &self,
        limit: i64,
    ) -> Result<Vec<StoredNotificationDelivery>, StorageError> {
        self.db
            .query(
                "SELECT d.id, d.event_id, d.destination_id, d.status, d.attempt_count,
                    d.next_attempt_at, d.claimed_until, d.last_http_status, d.last_error,
                    d.delivered_at, d.created_at, d.updated_at,
                    e.event_type, e.schema_version, e.occurred_at, e.payload_json,
                    n.name, n.url, n.allow_private_network,
                    n.provider_plugin_id, n.provider_config_json
             FROM notification_deliveries d
             JOIN notification_events e ON e.id = d.event_id
             JOIN notification_destinations n ON n.id = d.destination_id
             WHERE n.enabled = 1
               AND d.next_attempt_at <= unixepoch()
               AND (d.status = 'PENDING'
                    OR (d.status = 'RUNNING' AND d.claimed_until <= unixepoch()))
             ORDER BY d.next_attempt_at, d.created_at, d.id
             LIMIT ?",
            )
            .bind(limit.clamp(1, 100))
            .fetch_all(&self.db.pool)
            .await
            .map_err(self.db.sqlx_err())?
            .into_iter()
            .map(stored_notification_delivery)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.db.sqlx_err())
    }

    /// Deletes one bounded batch of delivered/failed delivery rows and then
    /// events that no longer have any delivery. Returns
    /// `(deliveries_deleted, events_deleted)`.
    pub(crate) async fn prune_notification_history(
        &self,
        cutoff: i64,
        batch_limit: i64,
    ) -> Result<(u64, u64), StorageError> {
        let deliveries = self
            .db
            .query(
                "DELETE FROM notification_deliveries
                 WHERE id IN (
                     SELECT id FROM notification_deliveries
                     WHERE created_at < ?
                       AND (status = 'DELIVERED' OR status = 'FAILED')
                     ORDER BY created_at, id
                     LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch_limit.clamp(1, 2_000))
            .execute(&self.db.pool)
            .await
            .map_err(self.db.sqlx_err())?
            .rows_affected();
        let events = self
            .db
            .query(
                "DELETE FROM notification_events
                 WHERE id IN (
                     SELECT events.id FROM notification_events events
                     WHERE events.created_at < ?
                       AND NOT EXISTS (
                           SELECT 1 FROM notification_deliveries deliveries
                           WHERE deliveries.event_id = events.id
                       )
                     ORDER BY events.created_at, events.id
                     LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch_limit.clamp(1, 2_000))
            .execute(&self.db.pool)
            .await
            .map_err(self.db.sqlx_err())?
            .rows_affected();
        Ok((deliveries, events))
    }

    pub(crate) async fn list_notification_deliveries(
        &self,
        offset: i64,
        limit: i64,
        status: Option<&str>,
        destination_id: Option<&str>,
    ) -> Result<Vec<StoredNotificationDelivery>, StorageError> {
        let clamped_limit = limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE);
        let clamped_offset = offset.max(0);
        let rows = match (status, destination_id) {
            (None, None) => {
                self.db
                    .query(NOTIFICATION_DELIVERIES_LIST_ALL_SQL)
                    .bind(clamped_limit)
                    .bind(clamped_offset)
                    .fetch_all(&self.db.pool)
                    .await
            }
            (Some(status), None) => {
                self.db
                    .query(NOTIFICATION_DELIVERIES_LIST_BY_STATUS_SQL)
                    .bind(status)
                    .bind(clamped_limit)
                    .bind(clamped_offset)
                    .fetch_all(&self.db.pool)
                    .await
            }
            (None, Some(destination_id)) => {
                self.db
                    .query(NOTIFICATION_DELIVERIES_LIST_BY_DESTINATION_SQL)
                    .bind(destination_id)
                    .bind(clamped_limit)
                    .bind(clamped_offset)
                    .fetch_all(&self.db.pool)
                    .await
            }
            (Some(status), Some(destination_id)) => {
                self.db
                    .query(NOTIFICATION_DELIVERIES_LIST_BY_STATUS_AND_DESTINATION_SQL)
                    .bind(status)
                    .bind(destination_id)
                    .bind(clamped_limit)
                    .bind(clamped_offset)
                    .fetch_all(&self.db.pool)
                    .await
            }
        };
        rows.map_err(self.db.sqlx_err())?
            .into_iter()
            .map(stored_notification_delivery)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn count_notification_deliveries(
        &self,
        status: Option<&str>,
        destination_id: Option<&str>,
    ) -> Result<i64, StorageError> {
        let count = match (status, destination_id) {
            (None, None) => {
                self.db
                    .query_scalar(NOTIFICATION_DELIVERIES_COUNT_ALL_SQL)
                    .fetch_one(&self.db.pool)
                    .await
            }
            (Some(status), None) => {
                self.db
                    .query_scalar(NOTIFICATION_DELIVERIES_COUNT_BY_STATUS_SQL)
                    .bind(status)
                    .fetch_one(&self.db.pool)
                    .await
            }
            (None, Some(destination_id)) => {
                self.db
                    .query_scalar(NOTIFICATION_DELIVERIES_COUNT_BY_DESTINATION_SQL)
                    .bind(destination_id)
                    .fetch_one(&self.db.pool)
                    .await
            }
            (Some(status), Some(destination_id)) => {
                self.db
                    .query_scalar(NOTIFICATION_DELIVERIES_COUNT_BY_STATUS_AND_DESTINATION_SQL)
                    .bind(status)
                    .bind(destination_id)
                    .fetch_one(&self.db.pool)
                    .await
            }
        };
        count.map_err(self.db.sqlx_err())
    }

    pub(crate) async fn claim_notification_delivery(
        &self,
        id: &str,
        lease_seconds: i64,
    ) -> Result<bool, StorageError> {
        self.db
            .query(
                "UPDATE notification_deliveries
             SET status = 'RUNNING',
                 attempt_count = attempt_count + 1,
                 claimed_until = unixepoch() + ?,
                 updated_at = unixepoch()
             WHERE id = ? AND (
                 status = 'PENDING'
                 OR (status = 'RUNNING' AND claimed_until <= unixepoch())
             )",
            )
            .bind(lease_seconds.max(1))
            .bind(id)
            .execute(&self.db.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn mark_notification_delivered(
        &self,
        id: &str,
        http_status: i64,
    ) -> Result<(), StorageError> {
        self.db
            .query(
                "UPDATE notification_deliveries
             SET status = 'DELIVERED', claimed_until = NULL, last_http_status = ?,
                 last_error = NULL, delivered_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ?",
            )
            .bind(http_status)
            .bind(id)
            .execute(&self.db.pool)
            .await
            .map(|_| ())
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn mark_notification_retry(
        &self,
        id: &str,
        status: &str,
        http_status: Option<i64>,
        error: &str,
        next_attempt_at: i64,
    ) -> Result<(), StorageError> {
        self.db
            .query(
                "UPDATE notification_deliveries
             SET status = ?, claimed_until = NULL, last_http_status = ?, last_error = ?,
                 next_attempt_at = ?, updated_at = unixepoch()
             WHERE id = ?",
            )
            .bind(status)
            .bind(http_status)
            .bind(error)
            .bind(next_attempt_at)
            .bind(id)
            .execute(&self.db.pool)
            .await
            .map(|_| ())
            .map_err(self.db.sqlx_err())
    }

    pub(crate) async fn retry_notification_delivery(&self, id: &str) -> Result<bool, StorageError> {
        self.db
            .query(
                "UPDATE notification_deliveries
             SET status = 'PENDING', attempt_count = 0, next_attempt_at = unixepoch(),
                 claimed_until = NULL, last_error = NULL, updated_at = unixepoch()
             WHERE id = ? AND status IN ('FAILED', 'DELIVERED')",
            )
            .bind(id)
            .execute(&self.db.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.db.sqlx_err())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;
    use sqlx::Row;

    #[tokio::test]
    async fn notification_deliveries_support_all_four_filter_combinations_with_index_seeks()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let repo = database.notifications();

        for (id, name) in [("dest-a", "Dest A"), ("dest-b", "Dest B")] {
            repo.create_notification_destination(NewNotificationDestination {
                id,
                name,
                url: "https://example.test/hook",
                enabled: true,
                allow_private_network: false,
                event_types_json: "[\"SCAN_COMPLETED\"]",
                payload_format: "LUX",
                provider_plugin_id: "builtin.webhook",
                provider_config_json: "{}",
            })
            .await?;
        }

        let all_dests = vec!["dest-a".to_owned(), "dest-b".to_owned()];
        for (event_id, dedupe_key, occurred_at) in [
            ("evt-1", "dedupe-1", 1_800_000_001_i64),
            ("evt-2", "dedupe-2", 1_800_000_002_i64),
        ] {
            repo.insert_notification_event_with_deliveries(
                NewNotificationEvent {
                    id: event_id,
                    event_type: "SCAN_COMPLETED",
                    schema_version: 1,
                    occurred_at,
                    dedupe_key,
                    payload_json: "{}",
                },
                &all_dests,
            )
            .await?;
        }

        let initial = repo.list_notification_deliveries(0, 20, None, None).await?;
        assert_eq!(initial.len(), 4);
        let dest_a_evt1 = initial
            .iter()
            .find(|d| d.destination_id == "dest-a" && d.event_id == "evt-1")
            .expect("dest-a evt-1 delivery");
        let dest_b_evt2 = initial
            .iter()
            .find(|d| d.destination_id == "dest-b" && d.event_id == "evt-2")
            .expect("dest-b evt-2 delivery");
        repo.mark_notification_delivered(&dest_a_evt1.id, 200)
            .await?;
        repo.mark_notification_retry(&dest_b_evt2.id, "FAILED", Some(500), "boom", 1_900_000_000)
            .await?;

        // 1. (None, None)
        assert_eq!(repo.count_notification_deliveries(None, None).await?, 4);
        assert_eq!(
            repo.list_notification_deliveries(0, 20, None, None)
                .await?
                .len(),
            4
        );

        // 2. (Some(status), None)
        assert_eq!(
            repo.count_notification_deliveries(Some("PENDING"), None)
                .await?,
            2
        );
        let pending = repo
            .list_notification_deliveries(0, 20, Some("PENDING"), None)
            .await?;
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|d| d.status == "PENDING"));

        // 3. (None, Some(destination_id))
        assert_eq!(
            repo.count_notification_deliveries(None, Some("dest-a"))
                .await?,
            2
        );
        let dest_a = repo
            .list_notification_deliveries(0, 20, None, Some("dest-a"))
            .await?;
        assert_eq!(dest_a.len(), 2);
        assert!(dest_a.iter().all(|d| d.destination_id == "dest-a"));

        // 4. (Some(status), Some(destination_id))
        assert_eq!(
            repo.count_notification_deliveries(Some("DELIVERED"), Some("dest-a"))
                .await?,
            1
        );
        let delivered_a = repo
            .list_notification_deliveries(0, 20, Some("DELIVERED"), Some("dest-a"))
            .await?;
        assert_eq!(delivered_a.len(), 1);
        assert_eq!(delivered_a[0].id, dest_a_evt1.id);

        // Verify SQLite EXPLAIN QUERY PLAN seeks indexes without full-table SCAN when filtered.
        let list_by_dest_plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {NOTIFICATION_DELIVERIES_LIST_BY_DESTINATION_SQL}"
            )))
            .bind("dest-a")
            .bind(20_i64)
            .bind(0_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            list_by_dest_plan
                .iter()
                .any(|d| d.contains("idx_notification_deliveries_destination")),
            "destination-filtered list must use destination index: {list_by_dest_plan:?}"
        );
        assert!(
            list_by_dest_plan.iter().all(|d| !d.contains("SCAN d")
                && !d.contains("SCAN notification_deliveries")
                && !d.contains("USE TEMP B-TREE")),
            "destination-filtered list must avoid full scan and filesort: {list_by_dest_plan:?}"
        );

        let list_by_status_plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {NOTIFICATION_DELIVERIES_LIST_BY_STATUS_SQL}"
            )))
            .bind("PENDING")
            .bind(20_i64)
            .bind(0_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            list_by_status_plan
                .iter()
                .any(|d| d.contains("idx_notification_deliveries_ready")),
            "status-filtered list must use status index: {list_by_status_plan:?}"
        );
        assert!(
            list_by_status_plan
                .iter()
                .all(|d| !d.contains("SCAN d") && !d.contains("SCAN notification_deliveries")),
            "status-filtered list must not scan notification_deliveries: {list_by_status_plan:?}"
        );

        let list_by_both_plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {NOTIFICATION_DELIVERIES_LIST_BY_STATUS_AND_DESTINATION_SQL}"
            )))
            .bind("PENDING")
            .bind("dest-a")
            .bind(20_i64)
            .bind(0_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            list_by_both_plan
                .iter()
                .all(|d| !d.contains("SCAN d") && !d.contains("SCAN notification_deliveries")),
            "status+destination list must not scan notification_deliveries: {list_by_both_plan:?}"
        );

        let count_by_dest_plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {NOTIFICATION_DELIVERIES_COUNT_BY_DESTINATION_SQL}"
            )))
            .bind("dest-a")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            count_by_dest_plan
                .iter()
                .any(|d| d.contains("idx_notification_deliveries_destination")),
            "destination-filtered count must use destination index: {count_by_dest_plan:?}"
        );

        let count_by_status_plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {NOTIFICATION_DELIVERIES_COUNT_BY_STATUS_SQL}"
            )))
            .bind("PENDING")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            count_by_status_plan
                .iter()
                .any(|d| d.contains("idx_notification_deliveries_ready")),
            "status-filtered count must use status index: {count_by_status_plan:?}"
        );

        let count_by_both_plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {NOTIFICATION_DELIVERIES_COUNT_BY_STATUS_AND_DESTINATION_SQL}"
            )))
            .bind("PENDING")
            .bind("dest-a")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            count_by_both_plan
                .iter()
                .all(|d| !d.contains("SCAN d") && !d.contains("SCAN notification_deliveries")),
            "status+destination count must not scan notification_deliveries: {count_by_both_plan:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn update_notification_destination_clears_url_with_empty_string_and_keeps_on_none()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let repo = database.notifications();

        repo.create_notification_destination(NewNotificationDestination {
            id: "dest-clear",
            name: "Provider Hook",
            url: "http://192.168.10.50:5401/notify",
            enabled: true,
            allow_private_network: true,
            event_types_json: "[\"SCAN_COMPLETED\"]",
            payload_format: "LUX",
            provider_plugin_id: "org.example.notifier",
            provider_config_json: "{}",
        })
        .await?;

        // `url: None` leaves the stored URL untouched.
        assert!(
            repo.update_notification_destination(
                "dest-clear",
                UpdateNotificationDestination {
                    name: Some("Renamed"),
                    url: None,
                    enabled: None,
                    allow_private_network: None,
                    event_types_json: None,
                    payload_format: None,
                    provider_plugin_id: None,
                    provider_config_json: None,
                },
            )
            .await?
        );
        let preserved = repo
            .find_notification_destination("dest-clear")
            .await?
            .expect("destination must exist");
        assert_eq!(preserved.name, "Renamed");
        assert_eq!(preserved.url, "http://192.168.10.50:5401/notify");

        // `url: Some("")` explicitly clears the stored URL.
        assert!(
            repo.update_notification_destination(
                "dest-clear",
                UpdateNotificationDestination {
                    name: None,
                    url: Some(""),
                    enabled: None,
                    allow_private_network: Some(false),
                    event_types_json: None,
                    payload_format: None,
                    provider_plugin_id: None,
                    provider_config_json: None,
                },
            )
            .await?
        );
        let cleared = repo
            .find_notification_destination("dest-clear")
            .await?
            .expect("destination must exist");
        assert_eq!(cleared.url, "");
        assert!(!cleared.allow_private_network);
        Ok(())
    }
}
