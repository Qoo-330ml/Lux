use super::*;
use crate::storage::{
    PlaybackAdmissionDecision, PlaybackAdmissionDenialReason, PlaybackAdmissionResult,
};

/// Upper bound for the session listing; live sessions on one server stay far below it.
const MAX_LISTED_PLAYBACK_SESSIONS: i64 = 500;

/// A single item source should never accumulate more active playback sessions than this.
const MAX_SESSIONS_PER_SOURCE: i64 = 32;

/// Row of the per-user playback policy read by
/// [`Database::reserve_playback_admission`]; `can_play` stays the raw `0`/`1` integer so the
/// conversion to [`bool`] happens in one place.
#[derive(Debug, sqlx::FromRow)]
struct PlaybackPolicyRow {
    can_play: i64,
    max_simultaneous_playbacks: i64,
}

/// Row of the active-playback aggregation read by
/// [`Database::reserve_playback_admission`]: `session_is_active` is `1` when the requested
/// session already holds an admission.
#[derive(Debug, sqlx::FromRow)]
struct PlaybackAdmissionCountsRow {
    active_count: i64,
    session_is_active: i64,
}

/// Row of the `RETURNING` clause of [`Database::record_playback_event`]'s user-item-state upsert.
#[derive(Debug, sqlx::FromRow)]
struct PlaySessionPointerRow {
    last_play_session_id: String,
    /// `is_played` as stored before this event flips it, so the flip is reported exactly once.
    is_played: i64,
    /// Persisted `position_ticks` after applying the upsert.
    position_ticks: i64,
}

/// Partial update payload applied to `user_item_state` by Emby's generic `UserData` endpoint.
#[derive(Clone, Debug, Default)]
pub(crate) struct UserItemDataPatch {
    pub(crate) is_played: Option<bool>,
    pub(crate) is_favorite: Option<bool>,
    pub(crate) position_ticks: Option<i64>,
    pub(crate) play_count: Option<i64>,
    pub(crate) last_played_at: Option<i64>,
    pub(crate) hide_from_resume: Option<bool>,
}

#[derive(Debug, sqlx::FromRow)]
struct EditableUserItemStateRow {
    position_ticks: i64,
    is_played: i64,
    is_favorite: i64,
    hide_from_resume: i64,
    play_count: i64,
    last_played_at: Option<i64>,
}

/// Row of the container-wide played aggregation read by
/// [`Database::sync_played_container_states`].
#[derive(Debug, sqlx::FromRow)]
struct PlayedParentStateRow {
    parent_id: String,
    is_played: i64,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyDirectPlaybackTicketUser {
    pub(crate) is_disabled: bool,
    pub(crate) deleted_at: Option<i64>,
    pub(crate) is_admin: bool,
    pub(crate) can_remote_access: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyDirectPlaybackTicketWithUser {
    pub(crate) ticket: StoredEmbyDirectPlaybackTicket,
    pub(crate) user: Option<StoredEmbyDirectPlaybackTicketUser>,
}

#[derive(sqlx::FromRow)]
struct EmbyDirectPlaybackTicketWithUserRow {
    user_id: String,
    play_session_id: String,
    authorization_device_id: Option<String>,
    authorization_client_name: Option<String>,
    expires_at: i64,
    revoked_at: Option<i64>,
    created_at: i64,
    live_is_disabled: Option<i64>,
    live_deleted_at: Option<i64>,
    live_is_admin: Option<i64>,
    live_can_remote_access: Option<i64>,
}

impl Database {
    pub(crate) async fn list_current_user_playback_sessions(
        &self,
        user_id: &str,
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<StoredPlaybackSession>, i64), StorageError> {
        self.list_current_playback_sessions_page(Some(user_id), page_size, offset)
            .await
    }

    pub(crate) async fn list_current_playback_sessions_page(
        &self,
        user_id: Option<&str>,
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<StoredPlaybackSession>, i64), StorageError> {
        let page_size = page_size.clamp(1, 100);
        let offset = offset.max(0);
        let total_count: i64 = match user_id {
            Some(user_id) => self
                .query_scalar(
                    "SELECT COUNT(*) FROM playback_sessions
                     WHERE user_id = ?
                       AND state != 'STOPPED'
                       AND last_event_at > unixepoch() - ?",
                )
                .bind(user_id)
                .bind(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?,
            None => self
                .query_scalar(
                    "SELECT COUNT(*) FROM playback_sessions
                     WHERE state != 'STOPPED'
                       AND last_event_at > unixepoch() - ?",
                )
                .bind(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?,
        };
        let mut statement = match user_id {
            Some(user_id) => self
                .query(
                    "SELECT id, user_id, item_id, media_source_id, play_session_id,
                            device_id, client, device_name, client_version, device_type,
                            remote_ip, state,
                            position_ticks, duration_ticks, is_paused, started_at,
                            last_event_at
                     FROM playback_sessions
                     WHERE user_id = ?
                       AND state != 'STOPPED'
                       AND last_event_at > unixepoch() - ?
                     ORDER BY last_event_at DESC, id ASC
                     LIMIT ? OFFSET ?",
                )
                .bind(user_id),
            None => self.query(
                "SELECT id, user_id, item_id, media_source_id, play_session_id,
                        device_id, client, device_name, client_version, device_type,
                        remote_ip, state,
                        position_ticks, duration_ticks, is_paused, started_at,
                        last_event_at
                 FROM playback_sessions
                 WHERE state != 'STOPPED'
                   AND last_event_at > unixepoch() - ?
                 ORDER BY last_event_at DESC, id ASC
                 LIMIT ? OFFSET ?",
            ),
        };
        statement = statement
            .bind(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
            .bind(page_size)
            .bind(offset);
        let sessions = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_playback_session)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((sessions, total_count))
    }

    pub(crate) async fn check_playback_admission(
        &self,
        user_id: &str,
        now: i64,
    ) -> Result<Option<PlaybackAdmissionResult>, StorageError> {
        let Some(policy) = self.get_user_playback_policy(user_id).await? else {
            return Ok(None);
        };
        let stale_before = now
            .max(0)
            .saturating_sub(PLAYBACK_SESSION_STALE_AFTER_SECONDS);
        let active_playback_count: i64 = self
            .query_scalar(
                "SELECT COUNT(*) FROM (
                     SELECT play_session_id FROM playback_admissions
                     WHERE user_id = ? AND state = 'ACTIVE' AND last_seen_at > ?
                     UNION
                     SELECT play_session_id FROM playback_sessions
                     WHERE user_id = ? AND state IN ('PLAYING', 'PAUSED') AND last_event_at > ?
                 ) active_playbacks",
            )
            .bind(user_id)
            .bind(stale_before)
            .bind(user_id)
            .bind(stale_before)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let decision = if !policy.can_play {
            PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::PlaybackDisabled)
        } else if policy.max_simultaneous_playbacks > 0
            && active_playback_count >= policy.max_simultaneous_playbacks
        {
            PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit)
        } else {
            PlaybackAdmissionDecision::Admitted
        };
        Ok(Some(PlaybackAdmissionResult {
            decision,
            active_playback_count,
            max_simultaneous_playbacks: policy.max_simultaneous_playbacks,
        }))
    }

    /// Reserves one admission slot, reusing a playback policy the caller already read.
    ///
    /// `known_policy` comes from the same request (resource authorization reads it to check the
    /// HLS tier). SQLite opens this transaction with `BEGIN IMMEDIATE`, which already serializes
    /// every writer, so reusing that snapshot cannot let two reservations pass one limit together
    /// and the `users` row does not have to be read again. PostgreSQL opens a plain
    /// `READ COMMITTED` transaction where the `FOR UPDATE` lock on that row is the only thing that
    /// serializes concurrent reservations for one user, so the row is still read there and the
    /// values it returns decide the admission.
    pub(crate) async fn reserve_playback_admission(
        &self,
        user_id: &str,
        play_session_id: &str,
        now: i64,
        known_policy: Option<&crate::storage::UserPlaybackPolicy>,
    ) -> Result<Option<PlaybackAdmissionResult>, StorageError> {
        let mut transaction = self.begin_playback_admission_transaction().await?;
        let row_lock = self.for_update_clause();
        let known_policy = known_policy.copied().filter(|_| row_lock.is_empty());
        let policy = match known_policy {
            Some(policy) => (policy.can_play, policy.max_simultaneous_playbacks),
            None => {
                let policy_query = self.select_sql(
                    "SELECT can_play, max_simultaneous_playbacks FROM users WHERE id = ?",
                    "SELECT can_play, max_simultaneous_playbacks FROM users WHERE id = ? FOR UPDATE",
                );
                let policy = self
                    .query_as::<PlaybackPolicyRow>(policy_query)
                    .bind(user_id)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                let Some(policy) = policy else {
                    transaction.commit().await.map_err(self.sqlx_err())?;
                    return Ok(None);
                };
                (policy.can_play != 0, policy.max_simultaneous_playbacks)
            }
        };
        let (can_play, limit) = policy;
        let now = now.max(0);
        let stale_before = now.saturating_sub(PLAYBACK_SESSION_STALE_AFTER_SECONDS);
        self.query(
            "UPDATE playback_admissions SET state = 'RELEASED'
             WHERE user_id = ? AND state = 'ACTIVE' AND last_seen_at <= ?",
        )
        .bind(user_id)
        .bind(stale_before)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        let active_sessions = self
            .query_as::<PlaybackAdmissionCountsRow>(
                "SELECT COUNT(*) AS active_count,
                        COALESCE(MAX(CASE WHEN play_session_id = ? THEN 1 ELSE 0 END), 0)
                            AS session_is_active
                 FROM (
                     SELECT play_session_id FROM playback_admissions
                     WHERE user_id = ? AND state = 'ACTIVE' AND last_seen_at > ?
                     UNION
                     SELECT play_session_id FROM playback_sessions
                     WHERE user_id = ? AND state IN ('PLAYING', 'PAUSED') AND last_event_at > ?
                 ) active_playbacks",
            )
            .bind(play_session_id)
            .bind(user_id)
            .bind(stale_before)
            .bind(user_id)
            .bind(stale_before)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let active_count = active_sessions.active_count;
        let session_is_active = active_sessions.session_is_active != 0;
        let decision = if !can_play {
            Some(PlaybackAdmissionDecision::Denied(
                PlaybackAdmissionDenialReason::PlaybackDisabled,
            ))
        } else if limit > 0 && active_count >= limit && !session_is_active {
            Some(PlaybackAdmissionDecision::Denied(
                PlaybackAdmissionDenialReason::ConcurrentLimit,
            ))
        } else {
            None
        };
        if let Some(decision) = decision {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(Some(PlaybackAdmissionResult {
                decision,
                active_playback_count: active_count,
                max_simultaneous_playbacks: limit,
            }));
        }

        self.query(
            "INSERT INTO playback_admissions (
                 user_id, play_session_id, state, admitted_at, last_seen_at
             ) VALUES (?, ?, 'ACTIVE', ?, ?)
             ON CONFLICT(user_id, play_session_id) DO UPDATE SET
                 state = 'ACTIVE',
                 admitted_at = CASE
                     WHEN playback_admissions.state = 'ACTIVE'
                      AND playback_admissions.last_seen_at > ?
                     THEN playback_admissions.admitted_at
                     ELSE excluded.admitted_at
                 END,
                 last_seen_at = excluded.last_seen_at",
        )
        .bind(user_id)
        .bind(play_session_id)
        .bind(now)
        .bind(now)
        .bind(stale_before)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        // The count above already reports whether this play session was part of the active set, so
        // the upsert adds exactly one row when it was not and none when it was. Recounting after the
        // write would restate the same union and cost another scan inside the write transaction.
        let active_playback_count = if session_is_active {
            active_count
        } else {
            active_count.saturating_add(1)
        };
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(Some(PlaybackAdmissionResult {
            decision: PlaybackAdmissionDecision::Admitted,
            active_playback_count,
            max_simultaneous_playbacks: limit,
        }))
    }

    /// How often a streaming session has to re-run the full admission.
    ///
    /// HLS segment and manifest GETs only *check* the slot, they do not write it: a request whose
    /// admission stamp is newer than this interval verifies the row and is served, and only the
    /// first request after the interval runs [`Self::reserve_playback_admission`], which moves the
    /// stamp to the request time and opens the next interval. The concurrent playback limit and
    /// `can_play` are therefore re-evaluated at most this long after a change, instead of never
    /// while a stream keeps asking for assets.
    pub(crate) const PLAYBACK_ADMISSION_RECHECK_INTERVAL_SECONDS: i64 = 30;

    /// Renews a live admission so the slot does not fall out of the active set.
    ///
    /// Callers that must keep the stamp moving (playback events, the session heartbeat) use this:
    /// it accepts any admission inside [`PLAYBACK_SESSION_STALE_AFTER_SECONDS`]. The asset path
    /// deliberately does not renew, so this is what keeps a streaming slot inside the active set
    /// between its periodic full admissions.
    pub(crate) async fn renew_existing_playback_admission(
        &self,
        user_id: &str,
        play_session_id: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        let renew_after = now
            .max(0)
            .saturating_sub(PLAYBACK_SESSION_STALE_AFTER_SECONDS);
        self.renew_playback_admission_after(user_id, play_session_id, now, renew_after)
            .await
    }

    /// Whether a streaming request (HLS segment/manifest or direct-play Range chunk) may skip
    /// the full admission.
    ///
    /// One read-only `SELECT`, no write: the slot counts as fresh only while it is active, was
    /// admitted less than [`Self::PLAYBACK_ADMISSION_RECHECK_INTERVAL_SECONDS`] ago, *and* the
    /// user still has `can_play != 0`. `false` means the caller has to run
    /// [`Self::reserve_playback_admission`], which enforces revocation/limits and re-opens the
    /// interval.
    pub(crate) async fn has_fresh_playback_admission(
        &self,
        user_id: &str,
        play_session_id: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        let not_before = now
            .max(0)
            .saturating_sub(Self::PLAYBACK_ADMISSION_RECHECK_INTERVAL_SECONDS);
        let fresh = self
            .query_scalar::<i64>(
                "SELECT 1 FROM playback_admissions pa
                 JOIN users u ON u.id = pa.user_id
                 WHERE pa.user_id = ? AND pa.play_session_id = ? AND pa.state = 'ACTIVE'
                   AND pa.last_seen_at > ?
                   AND u.can_play != 0",
            )
            .bind(user_id)
            .bind(play_session_id)
            .bind(not_before)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(fresh.is_some())
    }

    /// Moves an active admission's `last_seen_at` forward when it is newer than `renew_after`.
    ///
    /// The window is checked inside the statement so the renewal stays a single write: a row that
    /// is not newer than `renew_after` (or is not active) is left untouched and reported as not
    /// renewed.
    async fn renew_playback_admission_after(
        &self,
        user_id: &str,
        play_session_id: &str,
        now: i64,
        renew_after: i64,
    ) -> Result<bool, StorageError> {
        let query = self.select_sql(
            "UPDATE playback_admissions
             SET last_seen_at = MAX(last_seen_at, ?)
             WHERE user_id = ? AND play_session_id = ? AND state = 'ACTIVE'
               AND last_seen_at > ?",
            "UPDATE playback_admissions
             SET last_seen_at = GREATEST(last_seen_at, ?)
             WHERE user_id = ? AND play_session_id = ? AND state = 'ACTIVE'
               AND last_seen_at > ?",
        );
        self.query(query)
            .bind(now.max(0))
            .bind(user_id)
            .bind(play_session_id)
            .bind(renew_after)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.sqlx_err())
    }

    // Called after playback stop, failure, or expiry.
    pub(crate) async fn release_playback_admission(
        &self,
        user_id: &str,
        play_session_id: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        let query = self.select_sql(
            "UPDATE playback_admissions
             SET state = 'RELEASED', last_seen_at = MAX(last_seen_at, ?)
             WHERE user_id = ? AND play_session_id = ? AND state = 'ACTIVE'",
            "UPDATE playback_admissions
             SET state = 'RELEASED', last_seen_at = GREATEST(last_seen_at, ?)
             WHERE user_id = ? AND play_session_id = ? AND state = 'ACTIVE'",
        );
        self.query(query)
            .bind(now.max(0))
            .bind(user_id)
            .bind(play_session_id)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_user_item_played(
        &self,
        user_id: &str,
        item_id: &str,
        played: bool,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_item_state (user_id, item_id, is_played, play_count, last_played_at)
             VALUES (?, ?, ?, CASE WHEN ? = 1 THEN 1 ELSE 0 END,
                     CASE WHEN ? = 1 THEN unixepoch() ELSE NULL END)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 is_played = excluded.is_played,
                 play_count = CASE
                     WHEN excluded.is_played = 1 AND user_item_state.is_played = 0
                     THEN user_item_state.play_count + 1 ELSE user_item_state.play_count END,
                 last_played_at = CASE
                     WHEN excluded.is_played = 1 THEN unixepoch()
                     ELSE user_item_state.last_played_at END,
                 version = user_item_state.version + CASE
                     WHEN excluded.is_played != user_item_state.is_played THEN 1 ELSE 0 END",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(database_flag(played))
        .bind(database_flag(played))
        .bind(database_flag(played))
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.refresh_user_series_next_for_item(user_id, item_id)
            .await
    }

    pub(crate) async fn set_user_item_resume_hidden(
        &self,
        user_id: &str,
        item_id: &str,
        hidden: bool,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO user_item_state (user_id, item_id, hide_from_resume)
             VALUES (?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 hide_from_resume = excluded.hide_from_resume,
                 version = user_item_state.version + CASE
                     WHEN excluded.hide_from_resume != user_item_state.hide_from_resume THEN 1 ELSE 0 END",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(database_flag(hidden))
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.refresh_user_series_next_for_item_in(&mut transaction, user_id, item_id)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn set_user_item_favorite(
        &self,
        user_id: &str,
        item_id: &str,
        favorite: bool,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_item_state (user_id, item_id, is_favorite)
             VALUES (?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 is_favorite = excluded.is_favorite,
                 version = user_item_state.version + CASE
                     WHEN excluded.is_favorite != user_item_state.is_favorite THEN 1 ELSE 0 END",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(database_flag(favorite))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_user_item_data(
        &self,
        user_id: &str,
        item_id: &str,
        patch: UserItemDataPatch,
    ) -> Result<(), StorageError> {
        if patch.is_played.is_none()
            && patch.is_favorite.is_none()
            && patch.position_ticks.is_none()
            && patch.play_count.is_none()
            && patch.last_played_at.is_none()
            && patch.hide_from_resume.is_none()
        {
            return Ok(());
        }
        let refresh_next = patch.is_played.is_some()
            || patch.position_ticks.is_some()
            || patch.hide_from_resume.is_some();
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let existing = self
            .query_as::<EditableUserItemStateRow>(
                "SELECT position_ticks, is_played, is_favorite, hide_from_resume,
                        play_count, last_played_at
                 FROM user_item_state
                 WHERE user_id = ? AND item_id = ?",
            )
            .bind(user_id)
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;

        let prev_position = existing.as_ref().map_or(0, |row| row.position_ticks);
        let prev_played = existing.as_ref().is_some_and(|row| row.is_played != 0);
        let prev_favorite = existing.as_ref().is_some_and(|row| row.is_favorite != 0);
        let prev_hidden = existing
            .as_ref()
            .is_some_and(|row| row.hide_from_resume != 0);
        let prev_play_count = existing.as_ref().map_or(0, |row| row.play_count);
        let prev_last_played = existing.as_ref().and_then(|row| row.last_played_at);

        let next_position = patch.position_ticks.unwrap_or(prev_position).max(0);
        let next_played = patch.is_played.unwrap_or(prev_played);
        let next_favorite = patch.is_favorite.unwrap_or(prev_favorite);
        let next_hidden = patch.hide_from_resume.unwrap_or(prev_hidden);
        let next_play_count = if let Some(play_count) = patch.play_count {
            play_count.max(0)
        } else if patch.is_played == Some(true) && !prev_played {
            prev_play_count.saturating_add(1)
        } else {
            prev_play_count
        };
        let next_last_played = if let Some(last_played_at) = patch.last_played_at {
            Some(last_played_at)
        } else if patch.is_played == Some(true) {
            Some(current_unix_timestamp())
        } else {
            prev_last_played
        };

        let changed = existing.is_none()
            || next_position != prev_position
            || next_played != prev_played
            || next_favorite != prev_favorite
            || next_hidden != prev_hidden
            || next_play_count != prev_play_count
            || next_last_played != prev_last_played;

        if changed {
            self.query(
                "INSERT INTO user_item_state (
                     user_id, item_id, position_ticks, is_played, is_favorite,
                     hide_from_resume, play_count, last_played_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(user_id, item_id) DO UPDATE SET
                     position_ticks = excluded.position_ticks,
                     is_played = excluded.is_played,
                     is_favorite = excluded.is_favorite,
                     hide_from_resume = excluded.hide_from_resume,
                     play_count = excluded.play_count,
                     last_played_at = excluded.last_played_at,
                     version = user_item_state.version + 1",
            )
            .bind(user_id)
            .bind(item_id)
            .bind(next_position)
            .bind(database_flag(next_played))
            .bind(database_flag(next_favorite))
            .bind(database_flag(next_hidden))
            .bind(next_play_count)
            .bind(next_last_played)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            if refresh_next {
                self.refresh_user_series_next_for_item_in(&mut transaction, user_id, item_id)
                    .await?;
            }
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Records one playback event and reports the state it changed.
    ///
    /// The session row, the user item state, the optional admission renewal, and the resume
    /// pointer (only when the event is a state change or a played flip) commit together, so a
    /// single event costs one write transaction.
    pub(crate) async fn record_playback_event(
        &self,
        event: NewPlaybackEvent<'_>,
    ) -> Result<PlaybackEventEffects, StorageError> {
        macro_rules! playback_session_upsert_sql {
            ($max_fn:literal) => {
                concat!(
                    "INSERT INTO playback_sessions (
                        id, user_id, item_id, media_source_id, play_session_id,
                        device_id, client, device_name, client_version, device_type,
                        remote_ip, state,
                        position_ticks, duration_ticks, is_paused
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    ON CONFLICT(user_id, play_session_id) DO UPDATE SET
                        item_id = excluded.item_id,
                        media_source_id = excluded.media_source_id,
                        device_id = CASE
                            WHEN excluded.device_id = 'unknown' THEN playback_sessions.device_id
                            ELSE excluded.device_id END,
                        client = COALESCE(excluded.client, playback_sessions.client),
                        device_name = COALESCE(excluded.device_name, playback_sessions.device_name),
                        client_version = COALESCE(excluded.client_version, playback_sessions.client_version),
                        device_type = COALESCE(excluded.device_type, playback_sessions.device_type),
                        remote_ip = COALESCE(excluded.remote_ip, playback_sessions.remote_ip),
                        state = excluded.state,
                        position_ticks = ",
                    $max_fn,
                    "(playback_sessions.position_ticks, excluded.position_ticks),
                        duration_ticks = COALESCE(excluded.duration_ticks, playback_sessions.duration_ticks),
                        is_paused = excluded.is_paused,
                        last_event_at = unixepoch()"
                )
            };
        }
        macro_rules! same_session_sql {
            () => {
                "user_item_state.last_play_session_id = excluded.last_play_session_id"
            };
        }
        macro_rules! newer_session_sql {
            () => {
                "(user_item_state.last_play_session_id IS NULL OR EXISTS (
                    SELECT 1
                    FROM playback_sessions incoming
                    LEFT JOIN playback_sessions previous
                      ON previous.user_id = user_item_state.user_id
                     AND previous.play_session_id = user_item_state.last_play_session_id
                    WHERE incoming.user_id = excluded.user_id
                      AND incoming.item_id = excluded.item_id
                      AND incoming.play_session_id = excluded.last_play_session_id
                      AND (
                          previous.id IS NULL
                          OR incoming.started_at > previous.started_at
                          OR (incoming.started_at = previous.started_at AND incoming.id > previous.id)
                      )
                ))"
            };
        }
        macro_rules! user_item_state_upsert_sql {
            ($max_fn:literal) => {
                concat!(
                    "INSERT INTO user_item_state (
                        user_id, item_id, position_ticks, last_played_at, last_play_session_id
                     ) VALUES (?, ?, ?, unixepoch(), ?)
                     ON CONFLICT(user_id, item_id) DO UPDATE SET
                        position_ticks = CASE
                            WHEN ",
                    same_session_sql!(),
                    "
                            THEN ",
                    $max_fn,
                    "(user_item_state.position_ticks, excluded.position_ticks)
                            ELSE excluded.position_ticks END,
                        last_played_at = CASE
                            WHEN ",
                    same_session_sql!(),
                    " AND excluded.position_ticks <= user_item_state.position_ticks
                            THEN user_item_state.last_played_at
                            ELSE excluded.last_played_at END,
                        last_play_session_id = excluded.last_play_session_id,
                        hide_from_resume = 0,
                        version = user_item_state.version + CASE
                            WHEN ",
                    same_session_sql!(),
                    "
                                 AND excluded.position_ticks <= user_item_state.position_ticks
                                 AND user_item_state.hide_from_resume = 0
                            THEN 0 ELSE 1 END
                     WHERE ",
                    same_session_sql!(),
                    " OR ",
                    newer_session_sql!(),
                    "
                     RETURNING last_play_session_id, is_played, position_ticks"
                )
            };
        }
        const PLAYBACK_SESSION_UPSERT_SQLITE: &str = playback_session_upsert_sql!("MAX");
        const PLAYBACK_SESSION_UPSERT_POSTGRES: &str = playback_session_upsert_sql!("GREATEST");
        const RENEW_ADMISSION_SQLITE: &str = "UPDATE playback_admissions
             SET last_seen_at = MAX(last_seen_at, unixepoch())
             WHERE user_id = ? AND play_session_id = ? AND state = 'ACTIVE'
               AND last_seen_at > unixepoch() - ?";
        const RENEW_ADMISSION_POSTGRES: &str = "UPDATE playback_admissions
             SET last_seen_at = GREATEST(last_seen_at, unixepoch())
             WHERE user_id = ? AND play_session_id = ? AND state = 'ACTIVE'
               AND last_seen_at > unixepoch() - ?";
        const USER_ITEM_STATE_UPSERT_SQLITE: &str = user_item_state_upsert_sql!("MAX");
        const USER_ITEM_STATE_UPSERT_POSTGRES: &str = user_item_state_upsert_sql!("GREATEST");

        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let auto_played = event.duration_ticks.is_some_and(|duration_ticks| {
            playback_reached_played_threshold(
                event.position_ticks,
                duration_ticks,
                event.played_percent,
            )
        });
        let playback_session_query = self.select_sql(
            PLAYBACK_SESSION_UPSERT_SQLITE,
            PLAYBACK_SESSION_UPSERT_POSTGRES,
        );
        self.query(playback_session_query)
            .bind(Uuid::now_v7().to_string())
            .bind(event.user_id)
            .bind(event.item_id)
            .bind(event.media_source_id)
            .bind(event.play_session_id)
            .bind(event.device_id)
            .bind(event.client)
            .bind(event.device_name)
            .bind(event.client_version)
            .bind(event.device_type)
            .bind(event.remote_ip)
            .bind(event.state)
            .bind(event.position_ticks)
            .bind(event.duration_ticks)
            .bind(database_flag(event.is_paused))
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if event.renew_admission {
            let renew_query = self.select_sql(RENEW_ADMISSION_SQLITE, RENEW_ADMISSION_POSTGRES);
            self.query(renew_query)
                .bind(event.user_id)
                .bind(event.play_session_id)
                .bind(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let user_item_state_query = self.select_sql(
            USER_ITEM_STATE_UPSERT_SQLITE,
            USER_ITEM_STATE_UPSERT_POSTGRES,
        );
        let persisted_session = self
            .query_as::<PlaySessionPointerRow>(user_item_state_query)
            .bind(event.user_id)
            .bind(event.item_id)
            .bind(event.position_ticks)
            .bind(event.play_session_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let event_session_is_current = persisted_session
            .as_ref()
            .is_some_and(|row| row.last_play_session_id == event.play_session_id);
        // The upsert above left `is_played` alone, so this is the value the event starts from.
        let already_played = persisted_session
            .as_ref()
            .is_some_and(|row| row.is_played != 0);
        let persisted_position_ticks = persisted_session
            .as_ref()
            .map(|row| row.position_ticks)
            .unwrap_or(0);
        let previous_reached_played = event.duration_ticks.is_some_and(|duration_ticks| {
            event
                .previous_position_ticks
                .is_some_and(|previous_position_ticks| {
                    playback_reached_played_threshold(
                        previous_position_ticks,
                        duration_ticks,
                        event.played_percent,
                    )
                })
        });
        let persisted_reached_played = event.duration_ticks.is_some_and(|duration_ticks| {
            playback_reached_played_threshold(
                persisted_position_ticks,
                duration_ticks,
                event.played_percent,
            )
        });
        let mut is_played_changed = auto_played && event_session_is_current && !already_played;
        let rewatch_completed =
            auto_played && event_session_is_current && already_played && !previous_reached_played;
        if auto_played && event_session_is_current {
            let bump_rewatch_count = database_flag(rewatch_completed);
            self.query(
                "UPDATE user_item_state
                 SET is_played = 1,
                     play_count = CASE
                         WHEN is_played = 0 OR ? = 1 THEN play_count + 1 ELSE play_count END,
                     last_played_at = unixepoch(),
                     version = version + CASE WHEN is_played = 0 OR ? = 1 THEN 1 ELSE 0 END
                 WHERE user_id = ? AND item_id = ?",
            )
            .bind(bump_rewatch_count)
            .bind(bump_rewatch_count)
            .bind(event.user_id)
            .bind(event.item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else if event_session_is_current
            && already_played
            && !persisted_reached_played
            && persisted_position_ticks > 0
        {
            // A new rewatch session has progressed past the resume threshold without reaching
            // completion yet: clear `is_played` while preserving `play_count` so continue-watching
            // and episode resume track the active rewatch instead of staying stuck on a later episode.
            let minimum_ticks = self.resume_minimum_ticks_in(&mut transaction).await?;
            if persisted_position_ticks >= minimum_ticks {
                self.query(
                    "UPDATE user_item_state
                     SET is_played = 0,
                         last_played_at = unixepoch(),
                         version = version + 1
                     WHERE user_id = ? AND item_id = ? AND is_played = 1",
                )
                .bind(event.user_id)
                .bind(event.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
                is_played_changed = true;
            }
        }
        // A plain progress tick leaves the derived pointer and the played container states alone;
        // only a start, pause, stop, played flip, or a position that crosses the resume threshold
        // can change what they hold. The crossing matters because it is what adds an item to, or
        // removes it from, continue-watching.
        let state_changed = event.previous_state != Some(event.state);
        let crossed_resume_threshold = match event.previous_position_ticks {
            Some(previous_position_ticks) if !state_changed => {
                let threshold = self
                    .resume_threshold_for_item_in(&mut transaction, event.item_id)
                    .await?;
                threshold.is_some_and(|minimum_ticks| {
                    (previous_position_ticks < minimum_ticks)
                        != (event.position_ticks < minimum_ticks)
                })
            }
            _ => false,
        };
        let mut container_scope = None;
        if state_changed || is_played_changed || rewatch_completed || crossed_resume_threshold {
            container_scope = self
                .refresh_user_series_next_for_item_in(
                    &mut transaction,
                    event.user_id,
                    event.item_id,
                )
                .await?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(PlaybackEventEffects {
            is_played_changed,
            container_scope,
        })
    }

    /// Recomputes the played state of the episode's season and series.
    ///
    /// Callers pass the scope when they already read it (the playback event path reads it while
    /// refreshing the resume pointer); otherwise this reads the episode row once.
    pub(crate) async fn sync_played_container_states(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<(), StorageError> {
        let episode_scope = self
            .query_as::<(Option<String>, Option<String>)>(
                "SELECT parent_id, series_id FROM media_items
                 WHERE id = ? AND item_type = 'EPISODE'",
            )
            .bind(item_id)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let Some((parent_id, series_id)) = episode_scope else {
            return Ok(());
        };
        let scope = PlaybackContainerScope {
            parent_id,
            series_id,
        };
        self.sync_played_container_states_for_scope(user_id, &scope)
            .await
    }

    /// Played-state sync for an episode whose container scope is already known.
    pub(crate) async fn sync_played_container_states_for_scope(
        &self,
        user_id: &str,
        scope: &PlaybackContainerScope,
    ) -> Result<(), StorageError> {
        let mut parent_ids = Vec::new();
        for candidate in [scope.parent_id.clone(), scope.series_id.clone()]
            .into_iter()
            .flatten()
        {
            if !parent_ids.contains(&candidate) {
                parent_ids.push(candidate);
            }
        }
        if parent_ids.is_empty() {
            return Ok(());
        }

        let parent_placeholders = sql_placeholders(parent_ids.len());
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let parent_state_sql = format!(
            "WITH parent_scope AS (
                 SELECT id, item_type FROM media_items WHERE id IN ({parent_placeholders})
             ), eligible AS (
                 SELECT parent_scope.id AS parent_id, episode.id AS episode_id
                 FROM parent_scope
                 JOIN media_items episode
                   ON parent_scope.item_type = 'SEASON'
                  AND episode.parent_id = parent_scope.id
                  AND episode.item_type = 'EPISODE'
                  AND episode.removed_at IS NULL
                  AND episode.has_available_source = 1
                 UNION ALL
                 SELECT parent_scope.id AS parent_id, episode.id AS episode_id
                 FROM parent_scope
                 JOIN media_items episode
                   ON parent_scope.item_type = 'SERIES'
                  AND episode.series_id = parent_scope.id
                  AND episode.item_type = 'EPISODE'
                  AND episode.removed_at IS NULL
                  AND episode.has_available_source = 1
             ), parent_states AS (
                 SELECT eligible.parent_id,
                        CASE WHEN COUNT(*) > 0
                                  AND SUM(CASE WHEN COALESCE(state.is_played, 0) = 0 THEN 1 ELSE 0 END) = 0
                             THEN 1 ELSE 0 END AS is_played
                 FROM eligible
                 LEFT JOIN user_item_state state
                   ON state.user_id = ? AND state.item_id = eligible.episode_id
                 GROUP BY eligible.parent_id
             )
             SELECT parent_scope.id AS parent_id,
                    COALESCE(parent_states.is_played, 0) AS is_played
             FROM parent_scope
             LEFT JOIN parent_states ON parent_states.parent_id = parent_scope.id"
        );
        let mut parent_state_query =
            self.query_as_dynamic::<PlayedParentStateRow>(sqlx::AssertSqlSafe(parent_state_sql));
        for parent_id in &parent_ids {
            parent_state_query = parent_state_query.bind(parent_id);
        }
        parent_state_query = parent_state_query.bind(user_id);
        let parent_states = parent_state_query
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(|row| (row.parent_id, row.is_played))
            .collect::<Vec<_>>();
        if parent_states.is_empty() {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(());
        }

        let values = std::iter::repeat_n("(?, ?, ?, CASE WHEN ? = 1 THEN 1 ELSE 0 END, CASE WHEN ? = 1 THEN unixepoch() ELSE NULL END)", parent_states.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut state_write = self.query_dynamic(sqlx::AssertSqlSafe(format!(
            "INSERT INTO user_item_state (user_id, item_id, is_played, play_count, last_played_at)
             VALUES {values}
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 is_played = excluded.is_played,
                 play_count = CASE
                     WHEN excluded.is_played = 1 AND user_item_state.is_played = 0
                     THEN user_item_state.play_count + 1 ELSE user_item_state.play_count END,
                 last_played_at = CASE
                     WHEN excluded.is_played = 1 THEN unixepoch()
                     ELSE user_item_state.last_played_at END,
                 version = user_item_state.version + CASE
                     WHEN excluded.is_played != user_item_state.is_played THEN 1 ELSE 0 END"
        )));
        for (parent_id, is_played) in parent_states {
            state_write = state_write
                .bind(user_id)
                .bind(parent_id)
                .bind(is_played)
                .bind(is_played)
                .bind(is_played);
        }
        state_write
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
        // The resume pointer only reads episode-level progress, so this sync does not touch it.
        // Whoever changed the episode state refreshes the pointer in its own transaction.
    }

    pub(crate) async fn list_playback_sessions(
        &self,
        user_id: Option<&str>,
        active_within_seconds: Option<i64>,
    ) -> Result<Vec<StoredPlaybackSession>, StorageError> {
        let active_within_seconds = active_within_seconds
            .unwrap_or(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
            .min(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
            .clamp(1, MAX_PLAYBACK_SESSION_WINDOW_SECONDS);
        let (query, bind) = if user_id.is_some() {
            (
                "SELECT id, user_id, item_id, media_source_id, play_session_id,
                        device_id, client, device_name, client_version, device_type,
                        remote_ip, state,
                        position_ticks, duration_ticks, is_paused, started_at,
                        last_event_at
                 FROM playback_sessions
                 WHERE user_id = ?
                   AND state != 'STOPPED'
                   AND last_event_at > unixepoch() - ?
                 ORDER BY last_event_at DESC, id
                 LIMIT ?",
                user_id,
            )
        } else {
            (
                "SELECT id, user_id, item_id, media_source_id, play_session_id,
                        device_id, client, device_name, client_version, device_type,
                        remote_ip, state,
                        position_ticks, duration_ticks, is_paused, started_at,
                        last_event_at
                 FROM playback_sessions
                 WHERE state != 'STOPPED'
                   AND last_event_at > unixepoch() - ?
                 ORDER BY last_event_at DESC, id
                 LIMIT ?",
                None,
            )
        };
        let mut statement = self.query(query);
        if let Some(user_id) = bind {
            statement = statement.bind(user_id);
        }
        statement = statement
            .bind(active_within_seconds)
            .bind(MAX_LISTED_PLAYBACK_SESSIONS);
        statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_playback_session)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_playback_session(
        &self,
        user_id: &str,
        play_session_id: &str,
    ) -> Result<Option<StoredPlaybackSession>, StorageError> {
        self.query(
            "SELECT id, user_id, item_id, media_source_id, play_session_id,
                    device_id, client, device_name, client_version, device_type,
                    remote_ip, state,
                    position_ticks, duration_ticks, is_paused, started_at,
                    last_event_at
             FROM playback_sessions
             WHERE user_id = ? AND play_session_id = ?",
        )
        .bind(user_id)
        .bind(play_session_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())?
        .map(stored_playback_session)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_playback_session_by_id(
        &self,
        session_id: &str,
    ) -> Result<Option<StoredPlaybackSession>, StorageError> {
        self.query(
            "SELECT id, user_id, item_id, media_source_id, play_session_id,
                    device_id, client, device_name, client_version, device_type,
                    remote_ip, state,
                    position_ticks, duration_ticks, is_paused, started_at,
                    last_event_at
             FROM playback_sessions
             WHERE id = ?",
        )
        .bind(session_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())?
        .map(stored_playback_session)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn stop_playback_session(
        &self,
        session_id: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE playback_sessions
             SET state = 'STOPPED', is_paused = 0, last_event_at = ?
             WHERE id = ?",
        )
        .bind(now)
        .bind(session_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_active_playback_session_for_stop(
        &self,
        user_id: &str,
        item_id: &str,
        media_source_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Result<Option<StoredPlaybackSession>, StorageError> {
        macro_rules! active_session_for_stop_sql {
            ($device_filter:literal, $media_source_filter:literal) => {
                concat!(
                    "SELECT id, user_id, item_id, media_source_id, play_session_id,
                            device_id, client, device_name, client_version, device_type,
                            remote_ip, state,
                            position_ticks, duration_ticks, is_paused, started_at,
                            last_event_at
                     FROM playback_sessions
                     WHERE user_id = ?
                       AND item_id = ?",
                    $device_filter,
                    "
                       AND state != 'STOPPED'
                       AND last_event_at > unixepoch() - ?",
                    $media_source_filter,
                    "
                     ORDER BY last_event_at DESC, id
                     LIMIT 2"
                )
            };
        }
        let query = match (device_id.is_some(), media_source_id.is_some()) {
            (false, false) => active_session_for_stop_sql!("", ""),
            (true, false) => active_session_for_stop_sql!(" AND device_id = ?", ""),
            (false, true) => active_session_for_stop_sql!("", " AND media_source_id = ?"),
            (true, true) => {
                active_session_for_stop_sql!(" AND device_id = ?", " AND media_source_id = ?")
            }
        };
        let mut statement = self.query(query);
        statement = statement.bind(user_id).bind(item_id);
        if let Some(device_id) = device_id {
            statement = statement.bind(device_id);
        }
        statement = statement.bind(PLAYBACK_SESSION_STALE_AFTER_SECONDS);
        if let Some(media_source_id) = media_source_id {
            statement = statement.bind(media_source_id);
        }
        let sessions = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_playback_session)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        if sessions.len() == 1 {
            Ok(sessions.into_iter().next())
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn find_active_playback_session(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<StoredPlaybackSession>, StorageError> {
        self.query(
            "SELECT id, user_id, item_id, media_source_id, play_session_id,
                    device_id, client, device_name, client_version, device_type,
                    remote_ip, state,
                    position_ticks, duration_ticks, is_paused, started_at,
                    last_event_at
             FROM playback_sessions
             WHERE user_id = ?
               AND item_id = ?
               AND state != 'STOPPED'
               AND last_event_at > unixepoch() - ?
             ORDER BY last_event_at DESC, id
             LIMIT 1",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(PLAYBACK_SESSION_STALE_AFTER_SECONDS)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())?
        .map(stored_playback_session)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn insert_web_playback_session(
        &self,
        session: NewWebPlaybackSession<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO web_playback_sessions (
                id, user_id, item_id, media_source_id, play_session_id,
                tier, plan, state, temp_dir, is_admin, expires_at, last_heartbeat_at,
                last_sequence, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, 'ACTIVE', ?, ?, ?, ?, -1, ?, ?)",
        )
        .bind(session.id)
        .bind(session.user_id)
        .bind(session.item_id)
        .bind(session.media_source_id)
        .bind(session.play_session_id)
        .bind(session.tier)
        .bind(session.plan)
        .bind(session.temp_dir)
        .bind(database_flag(session.is_admin))
        .bind(session.expires_at)
        .bind(session.now)
        .bind(session.now)
        .bind(session.now)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_web_playback_access_context(
        &self,
        session_id: &str,
        user_id: &str,
        device_id: Option<&str>,
        client_name: Option<&str>,
        updated_at: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE web_playback_sessions
             SET authorization_device_id = ?, authorization_client_name = ?, updated_at = ?
             WHERE id = ? AND user_id = ? AND state = 'ACTIVE'",
        )
        .bind(device_id)
        .bind(client_name)
        .bind(updated_at)
        .bind(session_id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    /// Reads one stored playback session together with its authorization device/client and the
    /// owning user's live access flags and playback policy in one query.
    ///
    /// Joining `users` here lets signed playback resource authorization enforce live demotion,
    /// disablement, remote-access, and playback-policy changes without separate `users` reads.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn find_web_playback_session_with_access_context(
        &self,
        session_id: &str,
    ) -> Result<
        Option<(
            StoredWebPlaybackSession,
            StoredWebPlaybackAccessContext,
            Option<(bool, bool, bool, crate::storage::UserPlaybackPolicy)>,
        )>,
        StorageError,
    > {
        let Some(row) = self
            .query(
                "SELECT wps.id, wps.user_id, wps.item_id, wps.media_source_id, wps.play_session_id,
                        wps.tier, wps.plan, wps.state, wps.temp_dir, wps.is_admin, wps.expires_at,
                        wps.last_heartbeat_at, wps.last_sequence, wps.video_codec, wps.audio_codec,
                        wps.video_bitrate, wps.audio_bitrate, wps.transcoding_container,
                        wps.created_at, wps.updated_at,
                        wps.authorization_device_id, wps.authorization_client_name,
                        u.is_disabled AS live_is_disabled,
                        u.is_admin AS live_is_admin,
                        u.can_remote_access AS live_can_remote_access,
                        u.can_play AS live_can_play,
                        u.max_simultaneous_playbacks AS live_max_simultaneous_playbacks,
                        u.allow_remux AS live_allow_remux,
                        u.allow_audio_transcode AS live_allow_audio_transcode,
                        u.allow_video_transcode AS live_allow_video_transcode
                 FROM web_playback_sessions wps
                 LEFT JOIN users u ON u.id = wps.user_id
                 WHERE wps.id = ?",
            )
            .bind(session_id)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let device_id: Option<String> =
            sqlx::Row::try_get(&row, "authorization_device_id").map_err(self.sqlx_err())?;
        let client_name: Option<String> =
            sqlx::Row::try_get(&row, "authorization_client_name").map_err(self.sqlx_err())?;
        let live_is_disabled: Option<i64> =
            sqlx::Row::try_get(&row, "live_is_disabled").map_err(self.sqlx_err())?;
        let live_is_admin: Option<i64> =
            sqlx::Row::try_get(&row, "live_is_admin").map_err(self.sqlx_err())?;
        let live_can_remote_access: Option<i64> =
            sqlx::Row::try_get(&row, "live_can_remote_access").map_err(self.sqlx_err())?;
        let live_can_play: Option<i64> =
            sqlx::Row::try_get(&row, "live_can_play").map_err(self.sqlx_err())?;
        let live_max_simultaneous_playbacks: Option<i64> =
            sqlx::Row::try_get(&row, "live_max_simultaneous_playbacks").map_err(self.sqlx_err())?;
        let live_allow_remux: Option<i64> =
            sqlx::Row::try_get(&row, "live_allow_remux").map_err(self.sqlx_err())?;
        let live_allow_audio_transcode: Option<i64> =
            sqlx::Row::try_get(&row, "live_allow_audio_transcode").map_err(self.sqlx_err())?;
        let live_allow_video_transcode: Option<i64> =
            sqlx::Row::try_get(&row, "live_allow_video_transcode").map_err(self.sqlx_err())?;
        let session = stored_web_playback_session(row).map_err(self.sqlx_err())?;
        let access = StoredWebPlaybackAccessContext {
            user_id: session.user_id.clone(),
            device_id,
            client_name,
        };
        let live_user = match (
            live_is_disabled,
            live_is_admin,
            live_can_remote_access,
            live_can_play,
            live_max_simultaneous_playbacks,
            live_allow_remux,
            live_allow_audio_transcode,
            live_allow_video_transcode,
        ) {
            (
                Some(is_disabled),
                Some(is_admin),
                Some(can_remote_access),
                Some(can_play),
                Some(max_simultaneous_playbacks),
                Some(allow_remux),
                Some(allow_audio_transcode),
                Some(allow_video_transcode),
            ) => Some((
                is_disabled != 0,
                is_admin != 0,
                can_remote_access != 0,
                crate::storage::UserPlaybackPolicy {
                    can_play: can_play != 0,
                    max_simultaneous_playbacks,
                    allow_remux: allow_remux != 0,
                    allow_audio_transcode: allow_audio_transcode != 0,
                    allow_video_transcode: allow_video_transcode != 0,
                },
            )),
            _ => None,
        };
        Ok(Some((session, access, live_user)))
    }

    /// Kept for the storage contract test that pins the `ACTIVE`-only access-context projection;
    /// resource authorization reads the same columns through
    /// [`Self::find_web_playback_session_with_access_context`].
    #[cfg(test)]
    pub(crate) async fn find_web_playback_access_context(
        &self,
        session_id: &str,
    ) -> Result<Option<StoredWebPlaybackAccessContext>, StorageError> {
        self.query_as::<StoredWebPlaybackAccessContext>(
            "SELECT user_id, authorization_device_id, authorization_client_name
             FROM web_playback_sessions
             WHERE id = ? AND state = 'ACTIVE'",
        )
        .bind(session_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn insert_emby_direct_playback_ticket(
        &self,
        ticket: NewEmbyDirectPlaybackTicket<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO emby_direct_playback_tickets (
                 user_id, play_session_id, authorization_device_id,
                 authorization_client_name, expires_at, created_at
             ) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(ticket.user_id)
        .bind(ticket.play_session_id)
        .bind(ticket.authorization_device_id)
        .bind(ticket.authorization_client_name)
        .bind(ticket.expires_at)
        .bind(ticket.created_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn ensure_legacy_emby_direct_playback_ticket(
        &self,
        user_id: &str,
        play_session_id: &str,
        expires_at: i64,
        created_at: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "INSERT INTO emby_direct_playback_tickets (
                 user_id, play_session_id, authorization_device_id,
                 authorization_client_name, expires_at, created_at
             ) VALUES (?, ?, NULL, NULL, ?, ?)
             ON CONFLICT(user_id, play_session_id) DO NOTHING",
        )
        .bind(user_id)
        .bind(play_session_id)
        .bind(expires_at)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn find_emby_direct_playback_ticket(
        &self,
        user_id: &str,
        play_session_id: &str,
    ) -> Result<Option<StoredEmbyDirectPlaybackTicket>, StorageError> {
        self.query_as::<StoredEmbyDirectPlaybackTicket>(
            "SELECT user_id, play_session_id, authorization_device_id,
                    authorization_client_name, expires_at, revoked_at, created_at
             FROM emby_direct_playback_tickets
             WHERE user_id = ? AND play_session_id = ?",
        )
        .bind(user_id)
        .bind(play_session_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Joined lookup of an Emby direct-playback ticket together with the live user state in one
    /// round-trip on `self.read_pool()`.
    pub(crate) async fn find_emby_direct_playback_ticket_with_user(
        &self,
        user_id: &str,
        play_session_id: &str,
    ) -> Result<Option<StoredEmbyDirectPlaybackTicketWithUser>, StorageError> {
        let Some(row) = self
            .query_as::<EmbyDirectPlaybackTicketWithUserRow>(
                "SELECT t.user_id, t.play_session_id, t.authorization_device_id,
                        t.authorization_client_name, t.expires_at, t.revoked_at, t.created_at,
                        u.is_disabled AS live_is_disabled,
                        u.deleted_at AS live_deleted_at,
                        u.is_admin AS live_is_admin,
                        u.can_remote_access AS live_can_remote_access
                 FROM emby_direct_playback_tickets t
                 LEFT JOIN users u ON u.id = t.user_id
                 WHERE t.user_id = ? AND t.play_session_id = ?",
            )
            .bind(user_id)
            .bind(play_session_id)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let user = match (
            row.live_is_disabled,
            row.live_is_admin,
            row.live_can_remote_access,
        ) {
            (Some(is_disabled), Some(is_admin), Some(can_remote_access)) => {
                Some(StoredEmbyDirectPlaybackTicketUser {
                    is_disabled: is_disabled != 0,
                    deleted_at: row.live_deleted_at,
                    is_admin: is_admin != 0,
                    can_remote_access: can_remote_access != 0,
                })
            }
            _ => None,
        };
        Ok(Some(StoredEmbyDirectPlaybackTicketWithUser {
            ticket: StoredEmbyDirectPlaybackTicket {
                user_id: row.user_id,
                play_session_id: row.play_session_id,
                authorization_device_id: row.authorization_device_id,
                authorization_client_name: row.authorization_client_name,
                expires_at: row.expires_at,
                revoked_at: row.revoked_at,
                created_at: row.created_at,
            },
            user,
        }))
    }

    pub(crate) async fn revoke_emby_direct_playback_ticket(
        &self,
        user_id: &str,
        play_session_id: &str,
        revoked_at: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_direct_playback_tickets
             SET revoked_at = ?
             WHERE user_id = ? AND play_session_id = ? AND revoked_at IS NULL
               AND created_at <= ? AND expires_at >= ?",
        )
        .bind(revoked_at)
        .bind(user_id)
        .bind(play_session_id)
        .bind(revoked_at)
        .bind(revoked_at)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn revoke_all_emby_direct_playback_tickets_for_user(
        &self,
        user_id: &str,
        revoked_at: i64,
    ) -> Result<u64, StorageError> {
        self.query(
            "UPDATE emby_direct_playback_tickets
             SET revoked_at = CASE WHEN created_at > ? THEN created_at ELSE ? END
             WHERE user_id = ? AND revoked_at IS NULL AND expires_at >= ?",
        )
        .bind(revoked_at)
        .bind(revoked_at)
        .bind(user_id)
        .bind(revoked_at)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_expired_emby_direct_playback_tickets(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<u64, StorageError> {
        let limit = limit.clamp(1, 1_000);
        self.query(
            "DELETE FROM emby_direct_playback_tickets
             WHERE (user_id, play_session_id) IN (
                 SELECT user_id, play_session_id
                 FROM emby_direct_playback_tickets
                 WHERE expires_at < ?
                 ORDER BY expires_at, user_id, play_session_id
                 LIMIT ?
             )",
        )
        .bind(now.max(0))
        .bind(limit)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected())
        .map_err(self.sqlx_err())
    }

    /// Inserts one finished-transcode row; a session id is recorded at most once.
    ///
    /// Rows older than [`TRANSCODING_HISTORY_RETENTION_SECONDS`] are dropped in the same
    /// transaction so the table stays bounded without a background worker, and a stop pays one
    /// commit instead of two.
    pub(crate) async fn insert_transcoding_history(
        &self,
        entry: NewTranscodingHistory<'_>,
    ) -> Result<(), StorageError> {
        let now = entry.now;
        let mut transaction = self.begin_transcoding_history_transaction().await?;
        self.query(
            "INSERT INTO transcoding_history (
                 id, session_id, user_id, item_id, media_source_id, tier, outcome,
                 started_at, finished_at, wall_seconds, encoded_seconds, average_speed,
                 last_fps, output_bytes, failure_reason, created_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(session_id) DO NOTHING",
        )
        .bind(entry.id)
        .bind(entry.session_id)
        .bind(entry.user_id)
        .bind(entry.item_id)
        .bind(entry.media_source_id)
        .bind(entry.tier)
        .bind(entry.outcome)
        .bind(entry.started_at)
        .bind(entry.finished_at)
        .bind(entry.wall_seconds)
        .bind(entry.encoded_seconds)
        .bind(entry.average_speed)
        .bind(entry.last_fps)
        .bind(entry.output_bytes)
        .bind(entry.failure_reason)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        if let Err(error) = self
            .query(
                "DELETE FROM transcoding_history
                 WHERE finished_at < ?",
            )
            .bind(now.saturating_sub(TRANSCODING_HISTORY_RETENTION_SECONDS))
            .execute(&mut *transaction)
            .await
        {
            // The prune is best effort; it must not cost the history row its commit.
            tracing::warn!(%error, "failed to prune expired transcoding history rows");
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// One page of finished transcodes, newest first, with item title and user name.
    pub(crate) async fn transcoding_history_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<StoredTranscodingHistory>, i64), StorageError> {
        let total: i64 = self
            .query_scalar("SELECT COUNT(*) FROM transcoding_history")
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let rows = self
            .query_as::<StoredTranscodingHistory>(
                "SELECT h.id, h.session_id, h.user_id, u.display_name AS user_name,
                        h.item_id, mi.title AS item_title, mi.item_type, h.media_source_id,
                        h.tier, h.outcome, h.started_at, h.finished_at, h.wall_seconds,
                        h.encoded_seconds, h.average_speed, h.last_fps, h.output_bytes,
                        h.failure_reason
                 FROM transcoding_history h
                 LEFT JOIN users u ON u.id = h.user_id
                 LEFT JOIN media_items mi ON mi.id = h.item_id
                 ORDER BY h.finished_at DESC, h.id DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(limit.clamp(1, 50))
            .bind(offset.max(0))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    /// Active server-side transcoding sessions for the admin progress list, newest first.
    pub(crate) async fn active_server_transcoding_sessions(
        &self,
        limit: i64,
    ) -> Result<Vec<StoredTranscodingSessionRow>, StorageError> {
        self.query_as::<StoredTranscodingSessionRow>(
            "SELECT w.id AS session_id, w.play_session_id, w.user_id,
                    u.display_name AS user_name,
                    w.item_id, mi.title AS item_title, mi.item_type, w.tier, w.state,
                    w.expires_at, w.created_at, w.updated_at, w.video_codec, w.audio_codec,
                    w.audio_bitrate, w.transcoding_container
             FROM web_playback_sessions w
             LEFT JOIN users u ON u.id = w.user_id
             LEFT JOIN media_items mi ON mi.id = w.item_id
             WHERE w.state = 'ACTIVE' AND w.plan = 'SERVER_HLS'
             ORDER BY w.updated_at DESC, w.id DESC
             LIMIT ?",
        )
        .bind(limit.clamp(1, 100))
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Records the tier actually running, after a hardware start fell back to software.
    pub(crate) async fn update_web_playback_session_tier(
        &self,
        session_id: &str,
        user_id: &str,
        tier: i64,
        plan: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        Ok(self
            .query(
                "UPDATE web_playback_sessions
                 SET tier = ?, plan = ?, updated_at = ?
                 WHERE id = ? AND user_id = ? AND state = 'ACTIVE'",
            )
            .bind(tier)
            .bind(plan)
            .bind(now)
            .bind(session_id)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1)
    }

    pub(crate) async fn set_web_playback_transcoding_details(
        &self,
        session_id: &str,
        user_id: &str,
        details: &WebPlaybackTranscodingDetails,
        now: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE web_playback_sessions
             SET video_codec = ?, audio_codec = ?, video_bitrate = ?, audio_bitrate = ?,
                 transcoding_container = ?, updated_at = ?
             WHERE id = ? AND user_id = ? AND state = 'ACTIVE'",
        )
        .bind(details.video_codec.as_deref())
        .bind(details.audio_codec.as_deref())
        .bind(details.video_bitrate)
        .bind(details.audio_bitrate)
        .bind(details.transcoding_container.as_deref())
        .bind(now)
        .bind(session_id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_web_playback_session(
        &self,
        session_id: &str,
    ) -> Result<Option<StoredWebPlaybackSession>, StorageError> {
        self.query(
            "SELECT id, user_id, item_id, media_source_id, play_session_id,
                    tier, plan, state, temp_dir, is_admin, expires_at, last_heartbeat_at,
                    last_sequence, video_codec, audio_codec, video_bitrate, audio_bitrate,
                    transcoding_container, created_at, updated_at
             FROM web_playback_sessions
             WHERE id = ?",
        )
        .bind(session_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())?
        .map(stored_web_playback_session)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_web_playback_sessions_for_playbacks(
        &self,
        play_session_ids: &[String],
    ) -> Result<Vec<StoredWebPlaybackSession>, StorageError> {
        if play_session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(play_session_ids.len());
        let query = format!(
            "SELECT id, user_id, item_id, media_source_id, play_session_id,
                    tier, plan, state, temp_dir, is_admin, expires_at, last_heartbeat_at,
                    last_sequence, video_codec, audio_codec, video_bitrate, audio_bitrate,
                    transcoding_container, created_at, updated_at
             FROM web_playback_sessions
             WHERE state = 'ACTIVE' AND play_session_id IN ({placeholders})"
        );
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
        for play_session_id in play_session_ids {
            statement = statement.bind(play_session_id);
        }
        statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_web_playback_session)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_active_web_playback_sessions_for_source(
        &self,
        user_id: &str,
        item_id: &str,
        media_source_id: &str,
        play_session_prefix: &str,
    ) -> Result<Vec<StoredWebPlaybackSession>, StorageError> {
        let play_session_pattern = format!("{play_session_prefix}:%");
        self.query(
            "SELECT id, user_id, item_id, media_source_id, play_session_id,
                    tier, plan, state, temp_dir, is_admin, expires_at, last_heartbeat_at,
                    last_sequence, video_codec, audio_codec, video_bitrate, audio_bitrate,
                    transcoding_container, created_at, updated_at
             FROM web_playback_sessions
             WHERE user_id = ? AND item_id = ? AND media_source_id = ?
               AND state = 'ACTIVE' AND play_session_id LIKE ?
             ORDER BY created_at ASC, id ASC
             LIMIT ?",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(media_source_id)
        .bind(play_session_pattern)
        .bind(MAX_SESSIONS_PER_SOURCE)
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_web_playback_session)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    /// The earliest moment at which one of the active Web playback sessions becomes reapable.
    ///
    /// A session is reapable once it expired (`expires_at`) or once it stopped heartbeating for
    /// `inactive_after_seconds` (server HLS sessions only). The reaper sleeps until this moment
    /// instead of polling on a fixed tick, so an idle server with no playback never wakes up for it.
    pub(crate) async fn next_web_playback_session_deadline(
        &self,
        inactive_after_seconds: i64,
    ) -> Result<Option<i64>, StorageError> {
        self.query_scalar::<Option<i64>>(
            "SELECT MIN(deadline) FROM (
                 SELECT expires_at AS deadline FROM web_playback_sessions WHERE state = 'ACTIVE'
                 UNION ALL
                 SELECT last_heartbeat_at + ? AS deadline FROM web_playback_sessions
                 WHERE state = 'ACTIVE' AND plan = 'SERVER_HLS'
             ) deadlines",
        )
        .bind(inactive_after_seconds.max(0))
        .fetch_one(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn take_expired_web_playback_sessions(
        &self,
        now: i64,
    ) -> Result<Vec<StoredWebPlaybackSession>, StorageError> {
        let rows = self
            .query(
                "SELECT id, user_id, item_id, media_source_id, play_session_id,
                        tier, plan, state, temp_dir, is_admin, expires_at, last_heartbeat_at,
                        last_sequence, video_codec, audio_codec, video_bitrate, audio_bitrate,
                        transcoding_container, created_at, updated_at
                 FROM web_playback_sessions
                 WHERE state = 'ACTIVE' AND expires_at < ?
                 ORDER BY expires_at ASC, id ASC
                 LIMIT 128",
            )
            .bind(now)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let sessions = rows
            .into_iter()
            .map(stored_web_playback_session)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        self.stop_selected_web_playback_sessions(sessions, now, "expires_at < ?", now)
            .await
    }

    pub(crate) async fn take_inactive_web_playback_sessions(
        &self,
        now: i64,
        inactive_after_seconds: i64,
    ) -> Result<Vec<StoredWebPlaybackSession>, StorageError> {
        let cutoff = now.saturating_sub(inactive_after_seconds.max(0));
        let rows = self
            .query(
                "SELECT id, user_id, item_id, media_source_id, play_session_id,
                        tier, plan, state, temp_dir, is_admin, expires_at, last_heartbeat_at,
                        last_sequence, video_codec, audio_codec, video_bitrate, audio_bitrate,
                        transcoding_container, created_at, updated_at
                 FROM web_playback_sessions
                 WHERE state = 'ACTIVE' AND plan = 'SERVER_HLS' AND last_heartbeat_at < ?
                 ORDER BY last_heartbeat_at ASC, id ASC
                 LIMIT 128",
            )
            .bind(cutoff)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let sessions = rows
            .into_iter()
            .map(stored_web_playback_session)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        self.stop_selected_web_playback_sessions(
            sessions,
            now,
            "plan = 'SERVER_HLS' AND last_heartbeat_at < ?",
            cutoff,
        )
        .await
    }

    async fn stop_selected_web_playback_sessions(
        &self,
        sessions: Vec<StoredWebPlaybackSession>,
        now: i64,
        eligibility: &str,
        eligibility_value: i64,
    ) -> Result<Vec<StoredWebPlaybackSession>, StorageError> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(sessions.len());
        let sql = format!(
            "UPDATE web_playback_sessions
             SET state = 'STOPPED', updated_at = ?
             WHERE id IN ({placeholders}) AND state = 'ACTIVE' AND {eligibility}
             RETURNING id"
        );
        let mut query = self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(sql));
        query = query.bind(now);
        for session in &sessions {
            query = query.bind(&session.id);
        }
        let stopped_ids = query
            .bind(eligibility_value)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .collect::<HashSet<_>>();
        Ok(sessions
            .into_iter()
            .filter(|session| stopped_ids.contains(&session.id))
            .collect())
    }

    pub(crate) async fn set_web_playback_temp_dir(
        &self,
        session_id: &str,
        temp_dir: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE web_playback_sessions
             SET temp_dir = ?, updated_at = ?
             WHERE id = ? AND state = 'ACTIVE'",
        )
        .bind(temp_dir)
        .bind(now)
        .bind(session_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    /// Touches an active Web playback session and returns its `play_session_id` in one statement
    /// so heartbeat callers do not need a follow-up `find_web_playback_session` SELECT.
    pub(crate) async fn touch_web_playback_session_with_play_session_id(
        &self,
        session_id: &str,
        user_id: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<String>(
            "UPDATE web_playback_sessions
             SET expires_at = ?, last_heartbeat_at = ?, updated_at = ?
             WHERE id = ? AND user_id = ? AND state = 'ACTIVE' AND expires_at >= ?
             RETURNING play_session_id",
        )
        .bind(expires_at)
        .bind(now)
        .bind(now)
        .bind(session_id)
        .bind(user_id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn stop_web_playback_session(
        &self,
        session_id: &str,
        user_id: &str,
        state: &str,
        now: i64,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE web_playback_sessions
             SET state = ?, updated_at = ?
             WHERE id = ? AND user_id = ? AND state = 'ACTIVE'",
        )
        .bind(state)
        .bind(now)
        .bind(session_id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn accept_web_playback_event(
        &self,
        event: NewWebPlaybackEvent<'_>,
    ) -> Result<WebPlaybackEventClaim, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let inserted = self
            .query(
                "INSERT INTO web_playback_events (
                    session_id, event_id, sequence, state,
                    position_ticks, duration_ticks, created_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(event.session_id)
            .bind(event.event_id)
            .bind(event.sequence)
            .bind(event.state)
            .bind(event.position_ticks)
            .bind(event.duration_ticks)
            .bind(event.now)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if inserted.rows_affected() == 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(WebPlaybackEventClaim::Duplicate);
        }
        let updated = self
            .query(
                "UPDATE web_playback_sessions
                 SET state = CASE WHEN ? = 'STOPPED' THEN 'STOPPED' ELSE state END,
                     last_sequence = ?,
                     last_heartbeat_at = CASE WHEN ? = 'STOPPED' THEN last_heartbeat_at ELSE ? END,
                     updated_at = ?
                 WHERE id = ? AND user_id = ? AND state = 'ACTIVE'
                   AND expires_at >= ? AND last_sequence < ?",
            )
            .bind(event.state)
            .bind(event.sequence)
            .bind(event.state)
            .bind(event.now)
            .bind(event.now)
            .bind(event.session_id)
            .bind(event.user_id)
            .bind(event.now)
            .bind(event.sequence)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(if updated.rows_affected() == 1 {
            WebPlaybackEventClaim::Accepted
        } else {
            WebPlaybackEventClaim::Stale
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredTranscodingSessionRow {
    pub(crate) session_id: String,
    pub(crate) play_session_id: String,
    pub(crate) user_id: String,
    pub(crate) user_name: Option<String>,
    pub(crate) item_id: String,
    pub(crate) item_title: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) tier: i64,
    pub(crate) state: String,
    pub(crate) expires_at: i64,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) video_codec: Option<String>,
    pub(crate) audio_codec: Option<String>,
    pub(crate) audio_bitrate: Option<i64>,
    pub(crate) transcoding_container: Option<String>,
}

/// Transcode history is diagnostic data, not business data: keep a month.
const TRANSCODING_HISTORY_RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;

pub(crate) struct NewTranscodingHistory<'a> {
    pub(crate) id: &'a str,
    pub(crate) session_id: &'a str,
    pub(crate) user_id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) media_source_id: Option<&'a str>,
    pub(crate) tier: i64,
    pub(crate) outcome: &'a str,
    pub(crate) started_at: i64,
    pub(crate) finished_at: i64,
    pub(crate) wall_seconds: i64,
    pub(crate) encoded_seconds: Option<i64>,
    pub(crate) average_speed: Option<f64>,
    pub(crate) last_fps: Option<f64>,
    pub(crate) output_bytes: Option<i64>,
    pub(crate) failure_reason: Option<&'a str>,
    pub(crate) now: i64,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredTranscodingHistory {
    pub(crate) id: String,
    pub(crate) session_id: String,
    pub(crate) user_id: String,
    pub(crate) user_name: Option<String>,
    pub(crate) item_id: String,
    pub(crate) item_title: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) media_source_id: Option<String>,
    pub(crate) tier: i64,
    pub(crate) outcome: String,
    pub(crate) started_at: i64,
    pub(crate) finished_at: i64,
    pub(crate) wall_seconds: i64,
    pub(crate) encoded_seconds: Option<i64>,
    pub(crate) average_speed: Option<f64>,
    pub(crate) last_fps: Option<f64>,
    pub(crate) output_bytes: Option<i64>,
    pub(crate) failure_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;
    use sqlx::FromRow;

    #[test]
    fn session_listing_bound_is_small_enough_to_stay_cheap() {
        assert!((100..=1000).contains(&MAX_LISTED_PLAYBACK_SESSIONS));
    }

    /// The reservation already knows whether the play session held an admission, so the total it
    /// reports after the upsert is that count plus the row it just wrote. A second `UNION` scan
    /// would only restate it.
    #[tokio::test]
    async fn playback_admission_derives_the_new_total_without_a_second_count()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO users (
                 id, username_normalized, display_name, password_hash,
                 can_play, max_simultaneous_playbacks
             ) VALUES ('admission-user', 'admission-user', 'Admission', 'hash', 1, 2)",
        )
        .execute(database.pool())
        .await?;

        database.reset_query_count();
        let reserved = database
            .reserve_playback_admission("admission-user", "play-session-a", 1_000, None)
            .await?
            .ok_or("the admission user must exist")?;
        assert_eq!(reserved.decision, PlaybackAdmissionDecision::Admitted);
        assert_eq!(reserved.active_playback_count, 1);
        assert_eq!(
            database.query_count(),
            4,
            "one policy read, the stale reclaim, the active count and the upsert"
        );

        // Reserving the session that already holds an admission must not raise the total.
        let renewed = database
            .reserve_playback_admission("admission-user", "play-session-a", 1_001, None)
            .await?
            .ok_or("the admission user must exist")?;
        assert_eq!(renewed.decision, PlaybackAdmissionDecision::Admitted);
        assert_eq!(renewed.active_playback_count, 1);
        Ok(())
    }

    /// The caller that just authorized the request already read this user's playback policy.
    /// Reusing that snapshot on SQLite (where `BEGIN IMMEDIATE` serializes writers anyway) leaves
    /// the quota check intact without a second read of the same `users` row.
    #[tokio::test]
    async fn playback_admission_reuses_the_policy_the_caller_already_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO users (
                 id, username_normalized, display_name, password_hash,
                 can_play, max_simultaneous_playbacks
             ) VALUES ('policy-user', 'policy-user', 'Policy', 'hash', 1, 2)",
        )
        .execute(database.pool())
        .await?;
        let policy = database
            .get_user_playback_policy("policy-user")
            .await?
            .ok_or("the policy user must exist")?;

        database.reset_query_count();
        let reserved = database
            .reserve_playback_admission("policy-user", "play-session-a", 1_000, Some(&policy))
            .await?
            .ok_or("the policy user must exist")?;
        assert_eq!(reserved.decision, PlaybackAdmissionDecision::Admitted);
        assert_eq!(reserved.active_playback_count, 1);
        assert_eq!(reserved.max_simultaneous_playbacks, 2);
        assert_eq!(
            database.query_count(),
            3,
            "the stale reclaim, the active count and the upsert"
        );
        Ok(())
    }

    /// Creates the user, library and movie that the transcoding readers join against.
    async fn insert_transcoding_fixtures(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('library-a', 'Library A', 'MIXED')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES ('user-a', 'user-a', 'User A', 'hash')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-a', 'library-a', 'MOVIE', 'Movie A', 'movie a', 'LOCAL_CONFIRMED')",
        )
        .execute(database.pool())
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn transcoding_history_page_decodes_named_row_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_transcoding_fixtures(&database).await?;
        database
            .insert_transcoding_history(NewTranscodingHistory {
                id: "history-a",
                session_id: "play-session-a",
                user_id: "user-a",
                item_id: "item-a",
                media_source_id: Some("source-a"),
                tier: 2,
                outcome: "COMPLETED",
                started_at: 100,
                finished_at: 300,
                wall_seconds: 200,
                encoded_seconds: Some(180),
                average_speed: Some(1.5),
                last_fps: Some(24.0),
                output_bytes: Some(4096),
                failure_reason: None,
                now: 300,
            })
            .await?;

        let (rows, total) = database.transcoding_history_page(10, 0).await?;
        assert_eq!(total, 1);
        let row = rows
            .first()
            .ok_or("transcoding history row was not returned")?;
        assert_eq!(row.id, "history-a");
        assert_eq!(row.session_id, "play-session-a");
        assert_eq!(row.user_id, "user-a");
        assert_eq!(row.user_name.as_deref(), Some("User A"));
        assert_eq!(row.item_id, "item-a");
        assert_eq!(row.item_title.as_deref(), Some("Movie A"));
        assert_eq!(row.item_type.as_deref(), Some("MOVIE"));
        assert_eq!(row.media_source_id.as_deref(), Some("source-a"));
        assert_eq!(row.tier, 2);
        assert_eq!(row.outcome, "COMPLETED");
        assert_eq!(row.started_at, 100);
        assert_eq!(row.finished_at, 300);
        assert_eq!(row.wall_seconds, 200);
        assert_eq!(row.encoded_seconds, Some(180));
        assert_eq!(row.average_speed, Some(1.5));
        assert_eq!(row.last_fps, Some(24.0));
        assert_eq!(row.output_bytes, Some(4096));
        assert_eq!(row.failure_reason, None);
        Ok(())
    }

    /// The finished-transcode write and its retention prune share one commit.
    ///
    /// Every stop used to pay two autocommits, i.e. two fsyncs on `synchronous=FULL`; the write
    /// path is judged by commit count, not by statement count
    /// (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` §2).
    #[tokio::test]
    async fn transcoding_history_write_and_prune_commit_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_transcoding_fixtures(&database).await?;
        sqlx::query(
            "INSERT INTO transcoding_history (
                 id, session_id, user_id, item_id, media_source_id, tier, outcome,
                 started_at, finished_at, wall_seconds, encoded_seconds, average_speed,
                 last_fps, output_bytes, failure_reason, created_at
             ) VALUES ('history-old', 'play-session-old', 'user-a', 'item-a', NULL, 2,
                       'COMPLETED', 1, 1, 1, NULL, NULL, NULL, NULL, NULL, 1)",
        )
        .execute(database.pool())
        .await?;

        let now = TRANSCODING_HISTORY_RETENTION_SECONDS + 60;
        database.reset_query_count();
        database.reset_transcoding_history_transaction_count();
        database
            .insert_transcoding_history(NewTranscodingHistory {
                id: "history-new",
                session_id: "play-session-new",
                user_id: "user-a",
                item_id: "item-a",
                media_source_id: None,
                tier: 2,
                outcome: "COMPLETED",
                started_at: 1,
                finished_at: now,
                wall_seconds: 1,
                encoded_seconds: None,
                average_speed: None,
                last_fps: None,
                output_bytes: None,
                failure_reason: None,
                now,
            })
            .await?;
        assert_eq!(
            database.query_count(),
            2,
            "the history insert and the retention delete"
        );
        assert_eq!(
            database.transcoding_history_transaction_count(),
            1,
            "both statements must commit once instead of twice"
        );

        let (rows, total) = database.transcoding_history_page(10, 0).await?;
        assert_eq!(total, 1, "the expired row was pruned");
        assert_eq!(
            rows.first().map(|row| row.id.as_str()),
            Some("history-new"),
            "the new row survives the same commit"
        );
        Ok(())
    }

    #[tokio::test]
    async fn active_server_transcoding_sessions_decodes_named_row_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_transcoding_fixtures(&database).await?;
        sqlx::query(
            "INSERT INTO web_playback_sessions (
                 id, user_id, item_id, media_source_id, play_session_id, tier, plan, state,
                 temp_dir, is_admin, expires_at, last_heartbeat_at, last_sequence,
                 video_codec, audio_codec, video_bitrate, audio_bitrate, transcoding_container,
                 created_at, updated_at
             ) VALUES (
                 'session-a', 'user-a', 'item-a', NULL, 'play-a', 3, 'SERVER_HLS', 'ACTIVE',
                 '/tmp/transcode', 0, 500, 150, 4,
                 'h264', 'aac', 2000, 128, 'mkv',
                 10, 20
             )",
        )
        .execute(database.pool())
        .await?;

        let rows = database.active_server_transcoding_sessions(10).await?;
        let row = rows
            .first()
            .ok_or("transcoding session row was not returned")?;
        assert_eq!(row.session_id, "session-a");
        assert_eq!(row.play_session_id, "play-a");
        assert_eq!(row.user_id, "user-a");
        assert_eq!(row.user_name.as_deref(), Some("User A"));
        assert_eq!(row.item_id, "item-a");
        assert_eq!(row.item_title.as_deref(), Some("Movie A"));
        assert_eq!(row.item_type.as_deref(), Some("MOVIE"));
        assert_eq!(row.tier, 3);
        assert_eq!(row.state, "ACTIVE");
        assert_eq!(row.expires_at, 500);
        assert_eq!(row.created_at, 10);
        assert_eq!(row.updated_at, 20);
        assert_eq!(row.video_codec.as_deref(), Some("h264"));
        assert_eq!(row.audio_codec.as_deref(), Some("aac"));
        assert_eq!(row.audio_bitrate, Some(128));
        assert_eq!(row.transcoding_container.as_deref(), Some("mkv"));
        Ok(())
    }

    #[tokio::test]
    async fn transcoding_rows_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error =
            StoredTranscodingHistory::from_row(&row).expect_err("missing columns must not panic");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        let error = StoredTranscodingSessionRow::from_row(&row)
            .expect_err("missing columns must not panic");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn find_web_playback_session_with_access_context_joins_live_user_and_policy_in_one_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_transcoding_fixtures(&database).await?;
        sqlx::query(
            "UPDATE users
             SET is_disabled = 0, is_admin = 1, can_remote_access = 1,
                 can_play = 1, max_simultaneous_playbacks = 3,
                 allow_remux = 1, allow_audio_transcode = 0, allow_video_transcode = 0
             WHERE id = 'user-a'",
        )
        .execute(database.pool())
        .await?;
        database
            .insert_web_playback_session(NewWebPlaybackSession {
                id: "joined-session",
                user_id: "user-a",
                item_id: "item-a",
                media_source_id: None,
                play_session_id: "lux-web:joined-session",
                tier: 1,
                plan: "SERVER_HLS",
                temp_dir: None,
                is_admin: false,
                expires_at: 9_999,
                now: 100,
            })
            .await?;
        assert!(
            database
                .set_web_playback_access_context(
                    "joined-session",
                    "user-a",
                    Some("dev-join"),
                    Some("Lux Web"),
                    101,
                )
                .await?
        );

        database.reset_query_count();
        let (session, access, live_user) = database
            .find_web_playback_session_with_access_context("joined-session")
            .await?
            .ok_or("joined playback session must exist")?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(session.id, "joined-session");
        assert!(!session.is_admin);
        assert_eq!(access.device_id.as_deref(), Some("dev-join"));
        assert_eq!(access.client_name.as_deref(), Some("Lux Web"));
        assert_eq!(
            live_user,
            Some((
                false,
                true,
                true,
                crate::storage::UserPlaybackPolicy {
                    can_play: true,
                    max_simultaneous_playbacks: 3,
                    allow_remux: true,
                    allow_audio_transcode: false,
                    allow_video_transcode: false,
                },
            ))
        );
        Ok(())
    }

    #[tokio::test]
    async fn sync_played_container_states_for_scope_updates_season_and_series_without_or_scan()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-tv', 'TV', 'SERIES')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES ('tv-user', 'tv-user', 'TV User', 'hash')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, title, sort_title,
                 identification_status, has_available_source
             ) VALUES
               ('series-1', 'lib-tv', 'SERIES', NULL, NULL, 'Show', 'show', 'LOCAL_CONFIRMED', 0),
               ('season-1', 'lib-tv', 'SEASON', 'series-1', 'series-1', 'S1', 's1', 'LOCAL_CONFIRMED', 0),
               ('ep-1', 'lib-tv', 'EPISODE', 'season-1', 'series-1', 'E1', 'e1', 'LOCAL_CONFIRMED', 1),
               ('ep-2', 'lib-tv', 'EPISODE', 'season-1', 'series-1', 'E2', 'e2', 'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, is_played, play_count)
             VALUES ('tv-user', 'ep-1', 1, 1), ('tv-user', 'ep-2', 1, 1)",
        )
        .execute(database.pool())
        .await?;

        let scope = PlaybackContainerScope {
            parent_id: Some("season-1".to_owned()),
            series_id: Some("series-1".to_owned()),
        };
        database
            .sync_played_container_states_for_scope("tv-user", &scope)
            .await?;

        let states: Vec<(String, i64)> = sqlx::query_as(
            "SELECT item_id, is_played FROM user_item_state
             WHERE user_id = 'tv-user' AND item_id IN ('season-1', 'series-1')
             ORDER BY item_id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            states,
            vec![("season-1".to_owned(), 1), ("series-1".to_owned(), 1)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn accept_web_playback_event_handles_coalesced_sequence_gaps_and_duplicates()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_transcoding_fixtures(&database).await?;
        database
            .insert_web_playback_session(NewWebPlaybackSession {
                id: "coalesce-sess",
                user_id: "user-a",
                item_id: "item-a",
                media_source_id: None,
                play_session_id: "lux-web:coalesce-sess",
                tier: 0,
                plan: "DIRECT",
                temp_dir: None,
                is_admin: false,
                expires_at: 9_999,
                now: 100,
            })
            .await?;

        let first = database
            .accept_web_playback_event(NewWebPlaybackEvent {
                session_id: "coalesce-sess",
                user_id: "user-a",
                event_id: "evt-1",
                sequence: 1,
                state: "PLAYING",
                position_ticks: 100,
                duration_ticks: Some(1_000),
                now: 101,
            })
            .await?;
        assert_eq!(first, WebPlaybackEventClaim::Accepted);

        let dup = database
            .accept_web_playback_event(NewWebPlaybackEvent {
                session_id: "coalesce-sess",
                user_id: "user-a",
                event_id: "evt-1",
                sequence: 1,
                state: "PLAYING",
                position_ticks: 100,
                duration_ticks: Some(1_000),
                now: 102,
            })
            .await?;
        assert_eq!(dup, WebPlaybackEventClaim::Duplicate);

        // Coalesced steady-state ticks skip sequences 2 and 3; sequence 4 persists cleanly.
        let after_gap = database
            .accept_web_playback_event(NewWebPlaybackEvent {
                session_id: "coalesce-sess",
                user_id: "user-a",
                event_id: "evt-4",
                sequence: 4,
                state: "PLAYING",
                position_ticks: 400,
                duration_ticks: Some(1_000),
                now: 131,
            })
            .await?;
        assert_eq!(after_gap, WebPlaybackEventClaim::Accepted);

        let stale = database
            .accept_web_playback_event(NewWebPlaybackEvent {
                session_id: "coalesce-sess",
                user_id: "user-a",
                event_id: "evt-3",
                sequence: 3,
                state: "PLAYING",
                position_ticks: 300,
                duration_ticks: Some(1_000),
                now: 132,
            })
            .await?;
        assert_eq!(stale, WebPlaybackEventClaim::Stale);

        let stored = database
            .find_web_playback_session("coalesce-sess")
            .await?
            .ok_or("session must exist")?;
        assert_eq!(stored.last_sequence, 4);
        assert_eq!(stored.last_heartbeat_at, 131);
        Ok(())
    }
}
