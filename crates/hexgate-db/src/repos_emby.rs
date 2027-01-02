//! Emby playback sessions, risk events, 5-dimension daily playback stats, shadow library,
//! path cache, and media segments (season intro marks, backfill queue, circuit breaker).

use std::collections::{BTreeSet, HashMap};

use chrono::{Duration as ChronoDuration, Local, Utc};
use hexgate_core::{HexError, Result};
use sqlx::{QueryBuilder, Sqlite};

use crate::models::*;
use crate::repos::{Store, db_err, normalize_utc_rfc3339, now_iso};
use crate::{parse_compat_timestamp, with_busy_retry};

const DEFAULT_PLAYBACK_STAT_TTL_SECS: i64 = 15 * 60;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurgeDeletedHostUserOutcome {
    pub accounts_deleted: u64,
    pub group_memberships_deleted: u64,
    pub request_policies_deleted: u64,
    pub request_votes_deleted: u64,
    pub requests_cancelled: u64,
}

fn normalize_playback_stat_ip(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower.strip_prefix("::ffff:").unwrap_or(&lower).to_string()
}

fn normalize_playback_stat_media_key(raw: &str) -> String {
    let mut s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    for prefix in ["来源=", "路径="] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    let lower = s.to_ascii_lowercase();
    if let Some(code) = lower.strip_prefix("pickcode:") {
        let c = code.trim();
        if !c.is_empty() {
            return format!("pickcode:{c}");
        }
    }
    if let Some(code) = lower.strip_prefix("pickcode=") {
        let c = code.trim();
        if !c.is_empty() {
            return format!("pickcode:{c}");
        }
    }
    if let Some(idx) = s.find('\0') {
        s = s[idx + 1..].trim();
    }
    let normalized_slash = s.replace('\\', "/");
    if normalized_slash.contains('/') {
        let trimmed = normalized_slash.trim_end_matches('/');
        if let Some(base) = trimmed.rsplit('/').next().map(str::trim)
            && !base.is_empty()
            && base != "."
        {
            return base.to_ascii_lowercase();
        }
    }
    normalized_slash.trim_matches('/').to_ascii_lowercase()
}

/// Build Go-compatible 5-dimension playback dedupe keys:
/// `sess:`, `uitem:`, `ipitem:`, `ipmedia:`, `umedia:` (plus single-field fallbacks).
pub fn build_playback_stat_dedupe_keys(ev: &PlaybackStatEvent) -> Vec<String> {
    let session_id = ev.session_id.trim();
    let user_id = ev.user_id.trim();
    let item_id = ev.item_id.trim();
    let client_ip = normalize_playback_stat_ip(&ev.client_ip);
    let media_key = normalize_playback_stat_media_key(&ev.media_key);

    let mut set = BTreeSet::new();
    let add = |set: &mut BTreeSet<String>, k: String| {
        if k.is_empty() {
            return;
        }
        let truncated: String = k.chars().take(256).collect();
        set.insert(truncated);
    };

    if !session_id.is_empty() && !item_id.is_empty() {
        add(&mut set, format!("sess:{session_id}|{item_id}"));
    }
    if !user_id.is_empty() && !item_id.is_empty() {
        add(&mut set, format!("uitem:{user_id}|{item_id}"));
    }
    if !client_ip.is_empty() && !item_id.is_empty() {
        add(&mut set, format!("ipitem:{client_ip}|{item_id}"));
    }
    if !client_ip.is_empty() && !media_key.is_empty() {
        add(&mut set, format!("ipmedia:{client_ip}|{media_key}"));
    }
    if !user_id.is_empty() && !media_key.is_empty() && item_id.is_empty() {
        add(&mut set, format!("umedia:{user_id}|{media_key}"));
    }

    if set.is_empty() {
        if !session_id.is_empty() {
            add(&mut set, format!("sess:{session_id}"));
        } else if !item_id.is_empty() {
            add(&mut set, format!("item:{item_id}"));
        } else if !media_key.is_empty() {
            add(&mut set, format!("media:{media_key}"));
        }
    }

    set.into_iter().collect()
}

impl Store {
    // -------------------------------------------------------------------------
    // Emby Playback Sessions (Idempotent Update vs Duplicate INSERT)
    // -------------------------------------------------------------------------

    /// Start a new playback session or update the currently active (`ended_at IS NULL`) session
    /// for the same `session_id` without inserting duplicate rows on repeated monitor polls.
    /// If the user switches to a different `item_id` within the same Emby session, the previous
    /// active row is closed cleanly and a new row is opened.
    pub async fn start_or_update_playback_session(
        &self,
        session: &EmbyPlaybackSessionRow,
    ) -> Result<i64> {
        let sid = session.session_id.trim();
        if sid.is_empty() {
            return Err(HexError::InvalidInput("session_id is required".into()));
        }
        let now = now_iso();
        let started_at = if session.started_at.trim().is_empty() {
            now.clone()
        } else {
            session.started_at.clone()
        };

        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let existing: Option<(i64, String, String)> = sqlx::query_as(
                "SELECT id, item_id, started_at FROM emby_playback_sessions WHERE session_id = ? AND ended_at IS NULL ORDER BY id DESC LIMIT 1",
            )
            .bind(sid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;

            if let Some((existing_id, existing_item_id, existing_started_at)) = existing {
                let same_item = existing_item_id.is_empty()
                    || session.item_id.is_empty()
                    || existing_item_id == session.item_id;
                if same_item {
                    let duration = if session.duration_seconds > 0 {
                        session.duration_seconds
                    } else if let (Some(st), Some(now_dt)) = (
                        parse_compat_timestamp(&existing_started_at),
                        parse_compat_timestamp(&now),
                    ) {
                        (now_dt - st).num_seconds().max(0)
                    } else {
                        0
                    };
                    sqlx::query(
                        r#"UPDATE emby_playback_sessions
                           SET emby_user_id = CASE WHEN ? <> '' THEN ? ELSE emby_user_id END,
                               emby_user_name = CASE WHEN ? <> '' THEN ? ELSE emby_user_name END,
                               item_id = CASE WHEN ? <> '' THEN ? ELSE item_id END,
                               media = CASE WHEN ? <> '' THEN ? ELSE media END,
                               source = CASE WHEN ? <> '' THEN ? ELSE source END,
                               driver = CASE WHEN ? <> '' THEN ? ELSE driver END,
                               ip = CASE WHEN ? <> '' THEN ? ELSE ip END,
                               network = CASE WHEN ? <> '' THEN ? ELSE network END,
                               location = CASE WHEN ? <> '' THEN ? ELSE location END,
                               client = CASE WHEN ? <> '' THEN ? ELSE client END,
                               device = CASE WHEN ? <> '' THEN ? ELSE device END,
                               duration_seconds = ?,
                               last_progress_percent = ?,
                               updated_at = ?
                           WHERE id = ?"#,
                    )
                    .bind(&session.emby_user_id)
                    .bind(&session.emby_user_id)
                    .bind(&session.emby_user_name)
                    .bind(&session.emby_user_name)
                    .bind(&session.item_id)
                    .bind(&session.item_id)
                    .bind(&session.media)
                    .bind(&session.media)
                    .bind(&session.source)
                    .bind(&session.source)
                    .bind(&session.driver)
                    .bind(&session.driver)
                    .bind(&session.ip)
                    .bind(&session.ip)
                    .bind(&session.network)
                    .bind(&session.network)
                    .bind(&session.location)
                    .bind(&session.location)
                    .bind(&session.client)
                    .bind(&session.client)
                    .bind(&session.device)
                    .bind(&session.device)
                    .bind(duration)
                    .bind(session.last_progress_percent)
                    .bind(&now)
                    .bind(existing_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    tx.commit().await.map_err(db_err)?;
                    return Ok(existing_id);
                }

                // Item changed inside the same Emby session: close previous row first.
                let prev_duration = parse_compat_timestamp(&existing_started_at)
                    .and_then(|st| parse_compat_timestamp(&now).map(|n| (n - st).num_seconds().max(0)))
                    .unwrap_or(0);
                sqlx::query(
                    "UPDATE emby_playback_sessions SET ended_at = ?, duration_seconds = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&now)
                .bind(prev_duration)
                .bind(&now)
                .bind(existing_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }

            let res = sqlx::query(
                r#"INSERT INTO emby_playback_sessions
                   (session_id, emby_user_id, emby_user_name, item_id, media, source, driver,
                    ip, network, location, client, device, started_at, ended_at,
                    duration_seconds, last_progress_percent, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?)"#,
            )
            .bind(sid)
            .bind(&session.emby_user_id)
            .bind(&session.emby_user_name)
            .bind(&session.item_id)
            .bind(&session.media)
            .bind(&session.source)
            .bind(&session.driver)
            .bind(&session.ip)
            .bind(&session.network)
            .bind(&session.location)
            .bind(&session.client)
            .bind(&session.device)
            .bind(&started_at)
            .bind(session.duration_seconds)
            .bind(session.last_progress_percent)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let id = res.last_insert_rowid();
            tx.commit().await.map_err(db_err)?;
            Ok(id)
        })
        .await
    }

    pub async fn end_playback_session(
        &self,
        session_id: &str,
        ended_at: Option<&str>,
        duration_seconds: i64,
        progress_percent: f64,
    ) -> Result<u64> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let end_ts = ended_at
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| now.clone());

        let res = sqlx::query(
            r#"UPDATE emby_playback_sessions
               SET ended_at = ?,
                   duration_seconds = CASE WHEN ? > 0 THEN ? ELSE duration_seconds END,
                   last_progress_percent = ?,
                   updated_at = ?
               WHERE session_id = ? AND ended_at IS NULL"#,
        )
        .bind(&end_ts)
        .bind(duration_seconds)
        .bind(duration_seconds)
        .bind(progress_percent)
        .bind(&now)
        .bind(sid)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn get_active_playback_session(
        &self,
        session_id: &str,
    ) -> Result<Option<EmbyPlaybackSessionRow>> {
        sqlx::query_as(
            "SELECT * FROM emby_playback_sessions WHERE session_id = ? AND ended_at IS NULL ORDER BY id DESC LIMIT 1",
        )
        .bind(session_id.trim())
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn query_playback_sessions(
        &self,
        q: &EmbyPlaybackSessionQuery,
    ) -> Result<(Vec<EmbyPlaybackSessionRow>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if q.active_only {
                qb.push(" AND ended_at IS NULL");
            }
            if let Some(u) = q.user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{u}%");
                qb.push(" AND (emby_user_id LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR emby_user_name LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
            if let Some(m) = q.media.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND media LIKE ");
                qb.push_bind(format!("%{m}%"));
            }
            if let Some(c) = q.client.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{c}%");
                qb.push(" AND (client LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR device LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
            if let Some(ip) = q.ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{ip}%");
                qb.push(" AND (ip LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR network LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
            if let Some(f) = q.from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND started_at >= ");
                qb.push_bind(f.to_string());
            }
            if let Some(t) = q.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND started_at <= ");
                qb.push_bind(t.to_string());
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM emby_playback_sessions");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = q.page.unwrap_or(1).max(1);
        let page_size = q.page_size.unwrap_or(50).clamp(1, 500);
        let offset = (page - 1) * page_size;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM emby_playback_sessions");
        push_where(&mut qb);
        qb.push(" ORDER BY started_at DESC, id DESC LIMIT ");
        qb.push_bind(page_size);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<EmbyPlaybackSessionRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    // -------------------------------------------------------------------------
    // Emby Risk Events
    // -------------------------------------------------------------------------

    pub async fn insert_risk_event(&self, ev: &EmbyRiskEventRow) -> Result<i64> {
        let now = if ev.created_at.trim().is_empty() {
            now_iso()
        } else {
            ev.created_at.clone()
        };
        let res = sqlx::query(
            r#"INSERT INTO emby_risk_events
               (rule_type, action, result, emby_user_id, emby_user_name, session_id, item_id,
                media, source, driver, ip, network, location, client, device,
                active_count, threshold, message, details, created_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&ev.rule_type)
        .bind(&ev.action)
        .bind(&ev.result)
        .bind(&ev.emby_user_id)
        .bind(&ev.emby_user_name)
        .bind(&ev.session_id)
        .bind(&ev.item_id)
        .bind(&ev.media)
        .bind(&ev.source)
        .bind(&ev.driver)
        .bind(&ev.ip)
        .bind(&ev.network)
        .bind(&ev.location)
        .bind(&ev.client)
        .bind(&ev.device)
        .bind(ev.active_count)
        .bind(ev.threshold)
        .bind(&ev.message)
        .bind(&ev.details)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn query_risk_events(
        &self,
        q: &EmbyRiskEventQuery,
    ) -> Result<(Vec<EmbyRiskEventRow>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(u) = q.user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{u}%");
                qb.push(" AND (emby_user_id LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR emby_user_name LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
            if let Some(v) = q
                .rule_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all")
            {
                qb.push(" AND rule_type = ");
                qb.push_bind(v.to_string());
            }
            if let Some(v) = q
                .result
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all")
            {
                qb.push(" AND result = ");
                qb.push_bind(v.to_string());
            }
            if let Some(v) = q
                .action
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all")
            {
                qb.push(" AND action = ");
                qb.push_bind(v.to_string());
            }
            if let Some(f) = q.from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND created_at >= ");
                qb.push_bind(f.to_string());
            }
            if let Some(t) = q.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND created_at <= ");
                qb.push_bind(t.to_string());
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM emby_risk_events");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = q.page.unwrap_or(1).max(1);
        let page_size = q.page_size.unwrap_or(50).clamp(1, 500);
        let offset = (page - 1) * page_size;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM emby_risk_events");
        push_where(&mut qb);
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(page_size);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<EmbyRiskEventRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    // -------------------------------------------------------------------------
    // Playback Daily Stats (Go 5-Dimension Dedupe + 15m TTL + Heatmap Range)
    // -------------------------------------------------------------------------

    /// Record a playback start event with Go's exact 5-dimension dedupe keys
    /// (`sess:`, `uitem:`, `ipitem:`, `ipmedia:`, `umedia:`) and 15-minute TTL.
    /// Returns `true` if the daily counter was incremented.
    pub async fn record_playback_stat(&self, ev: &PlaybackStatEvent) -> Result<bool> {
        let now_dt = ev
            .at
            .as_deref()
            .and_then(parse_compat_timestamp)
            .unwrap_or_else(Utc::now);
        let ttl_secs = ev
            .ttl_seconds
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_PLAYBACK_STAT_TTL_SECS);
        let now_str = now_dt.to_rfc3339();
        let expires_str = (now_dt + ChronoDuration::seconds(ttl_secs)).to_rfc3339();
        let date_str = now_dt.with_timezone(&Local).format("%Y-%m-%d").to_string();
        let keys = build_playback_stat_dedupe_keys(ev);

        with_busy_retry(|| {
            let keys = keys.clone();
            let now_str = now_str.clone();
            let expires_str = expires_str.clone();
            let date_str = date_str.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                sqlx::query("DELETE FROM playback_stat_dedupes WHERE expires_at <= ?")
                    .bind(&now_str)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;

                let mut already_recorded = false;
                if !keys.is_empty() {
                    let mut qb = QueryBuilder::<Sqlite>::new(
                        "SELECT dedupe_key FROM playback_stat_dedupes WHERE dedupe_key IN (",
                    );
                    let mut sep = qb.separated(", ");
                    for k in &keys {
                        sep.push_bind(k.as_str());
                    }
                    sep.push_unseparated(") AND expires_at > ");
                    qb.push_bind(now_str.as_str());

                    let existing: Vec<(String,)> = qb
                        .build_query_as()
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    already_recorded = !existing.is_empty();

                    for k in &keys {
                        sqlx::query(
                            r#"INSERT INTO playback_stat_dedupes (dedupe_key, expires_at)
                               VALUES (?, ?)
                               ON CONFLICT(dedupe_key) DO UPDATE SET expires_at = excluded.expires_at"#,
                        )
                        .bind(k)
                        .bind(&expires_str)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    }
                }

                if !already_recorded {
                    sqlx::query(
                        r#"INSERT INTO playback_daily_stats (date, count, updated_at)
                           VALUES (?, 1, ?)
                           ON CONFLICT(date) DO UPDATE SET
                             count = playback_daily_stats.count + 1,
                             updated_at = excluded.updated_at"#,
                    )
                    .bind(&date_str)
                    .bind(&now_str)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }

                tx.commit().await.map_err(db_err)?;
                Ok(!already_recorded)
            }
        })
        .await
    }

    /// List daily playback counts in `[start_date, end_date]` inclusive (for 12-week heatmap).
    pub async fn list_playback_daily_stats_range(
        &self,
        start_date: &str,
        end_date: &str,
    ) -> Result<Vec<PlaybackDailyStatRow>> {
        sqlx::query_as(
            "SELECT date, count, updated_at FROM playback_daily_stats WHERE date >= ? AND date <= ? ORDER BY date ASC",
        )
        .bind(start_date.trim())
        .bind(end_date.trim())
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_playback_daily_stats_map(
        &self,
        start_date: &str,
        end_date: &str,
    ) -> Result<HashMap<String, i64>> {
        let rows = self
            .list_playback_daily_stats_range(start_date, end_date)
            .await?;
        Ok(rows
            .into_iter()
            .filter(|r| !r.date.is_empty() && r.count > 0)
            .map(|r| (r.date, r.count))
            .collect())
    }

    // -------------------------------------------------------------------------
    // Emby Shadow Episodes & Sync State
    // -------------------------------------------------------------------------

    pub async fn upsert_emby_shadow_episodes_batch(
        &self,
        episodes: &[EmbyShadowEpisodeRow],
    ) -> Result<usize> {
        if episodes.is_empty() {
            return Ok(0);
        }
        const TARGET_BATCH_SIZE: usize = 500;

        // Group rows by trimmed `item_id` so multi-episode single files (which share one `item_id`)
        // are NEVER split across two `DELETE FROM emby_shadow_episodes WHERE item_id = ?`
        // transactions when batching large syncs.
        let mut group_order: Vec<String> = Vec::new();
        let mut groups: std::collections::HashMap<String, Vec<&EmbyShadowEpisodeRow>> =
            std::collections::HashMap::new();
        let mut empty_id_rows: Vec<&EmbyShadowEpisodeRow> = Vec::new();
        for ep in episodes {
            let item_id = ep.item_id.trim();
            if item_id.is_empty() {
                empty_id_rows.push(ep);
            } else {
                groups
                    .entry(item_id.to_owned())
                    .or_insert_with(|| {
                        group_order.push(item_id.to_owned());
                        Vec::new()
                    })
                    .push(ep);
            }
        }

        let mut chunks: Vec<Vec<&EmbyShadowEpisodeRow>> = Vec::new();
        let mut current: Vec<&EmbyShadowEpisodeRow> = Vec::new();
        for key in group_order {
            if let Some(rows) = groups.remove(&key) {
                if !current.is_empty() && current.len() + rows.len() > TARGET_BATCH_SIZE {
                    chunks.push(std::mem::take(&mut current));
                }
                current.extend(rows);
            }
        }
        for row in empty_id_rows {
            if current.len() >= TARGET_BATCH_SIZE {
                chunks.push(std::mem::take(&mut current));
            }
            current.push(row);
        }
        if !current.is_empty() {
            chunks.push(current);
        }

        let now = now_iso();
        let mut total_written = 0usize;
        for chunk in chunks {
            let written = with_busy_retry(|| async {
                let mut tx = self.begin_immediate().await?;
                // Delete stale mappings by item_id first so reused Emby items never leave orphan rows.
                let mut seen_items = BTreeSet::new();
                for ep in &chunk {
                    let item_id = ep.item_id.trim();
                    if !item_id.is_empty() && seen_items.insert(item_id.to_string()) {
                        sqlx::query("DELETE FROM emby_shadow_episodes WHERE item_id = ?")
                            .bind(item_id)
                            .execute(&mut *tx)
                            .await
                            .map_err(db_err)?;
                    }
                }
                for ep in &chunk {
                    let seen_at = if ep.seen_at.trim().is_empty() {
                        now.clone()
                    } else {
                        ep.seen_at.clone()
                    };
                    sqlx::query(
                        r#"INSERT INTO emby_shadow_episodes
                           (item_id, series_id, series_name, tmdb_id, season_number, episode_number,
                            path, emby_date_created, emby_date_last_saved, seen_at, created_at, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                           ON CONFLICT(tmdb_id, season_number, episode_number) DO UPDATE SET
                             item_id = excluded.item_id,
                             series_id = excluded.series_id,
                             series_name = excluded.series_name,
                             path = excluded.path,
                             emby_date_created = excluded.emby_date_created,
                             emby_date_last_saved = excluded.emby_date_last_saved,
                             seen_at = excluded.seen_at,
                             updated_at = excluded.updated_at"#,
                    )
                    .bind(ep.item_id.trim())
                    .bind(ep.series_id.trim())
                    .bind(&ep.series_name)
                    .bind(ep.tmdb_id)
                    .bind(ep.season_number)
                    .bind(ep.episode_number)
                    .bind(&ep.path)
                    .bind(&ep.emby_date_created)
                    .bind(&ep.emby_date_last_saved)
                    .bind(&seen_at)
                    .bind(&now)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }
                tx.commit().await.map_err(db_err)?;
                Ok(chunk.len())
            })
            .await?;
            total_written += written;
        }
        Ok(total_written)
    }

    pub async fn delete_emby_shadow_episodes_by_item_id(&self, item_id: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM emby_shadow_episodes WHERE item_id = ?")
            .bind(item_id.trim())
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn delete_stale_emby_shadow_episodes(&self, before_iso: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM emby_shadow_episodes WHERE seen_at < ?")
            .bind(before_iso)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn has_emby_shadow_episode(
        &self,
        tmdb_id: i64,
        season_number: i64,
        episode_number: i64,
    ) -> Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM emby_shadow_episodes WHERE tmdb_id = ? AND season_number = ? AND episode_number = ? LIMIT 1",
        )
        .bind(tmdb_id)
        .bind(season_number)
        .bind(episode_number)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.is_some())
    }

    pub async fn list_emby_shadow_episodes_by_tmdb(
        &self,
        tmdb_id: i64,
        season_number: Option<i64>,
    ) -> Result<Vec<EmbyShadowEpisodeRow>> {
        if let Some(season) = season_number.filter(|&s| s > 0) {
            sqlx::query_as(
                "SELECT * FROM emby_shadow_episodes WHERE tmdb_id = ? AND season_number = ? ORDER BY season_number ASC, episode_number ASC",
            )
            .bind(tmdb_id)
            .bind(season)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM emby_shadow_episodes WHERE tmdb_id = ? ORDER BY season_number ASC, episode_number ASC",
            )
            .bind(tmdb_id)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn count_emby_shadow_episodes_by_tmdb(
        &self,
        tmdb_ids: &[i64],
    ) -> Result<HashMap<i64, i64>> {
        let mut out = HashMap::new();
        if tmdb_ids.is_empty() {
            return Ok(out);
        }
        for chunk in tmdb_ids.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT tmdb_id, COUNT(*) FROM emby_shadow_episodes WHERE tmdb_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(") GROUP BY tmdb_id");
            let rows: Vec<(i64, i64)> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for (tid, cnt) in rows {
                out.insert(tid, cnt);
            }
        }
        Ok(out)
    }

    pub async fn count_emby_shadow_episodes(&self) -> Result<i64> {
        let (cnt,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM emby_shadow_episodes")
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        Ok(cnt)
    }

    pub async fn get_emby_shadow_sync_state(
        &self,
        name: &str,
    ) -> Result<Option<EmbyShadowSyncStateRow>> {
        sqlx::query_as("SELECT * FROM emby_shadow_sync_state WHERE name = ?")
            .bind(name.trim())
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn set_emby_shadow_sync_state(&self, name: &str, last_synced: &str) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO emby_shadow_sync_state (name, last_synced, created_at, updated_at)
               VALUES (?, ?, ?, ?)
               ON CONFLICT(name) DO UPDATE SET
                 last_synced = excluded.last_synced,
                 updated_at = excluded.updated_at"#,
        )
        .bind(name.trim())
        .bind(last_synced)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Emby Path Cache
    // -------------------------------------------------------------------------

    pub async fn get_emby_path_cache(&self, item_id: &str) -> Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT path_115 FROM emby_path_cache WHERE item_id = ? LIMIT 1")
                .bind(item_id.trim())
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row.map(|(p,)| p))
    }

    pub async fn get_emby_path_cache_row(&self, item_id: &str) -> Result<Option<EmbyPathCacheRow>> {
        sqlx::query_as("SELECT * FROM emby_path_cache WHERE item_id = ? LIMIT 1")
            .bind(item_id.trim())
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn set_emby_path_cache(&self, item_id: &str, path_115: &str) -> Result<()> {
        let item_id = item_id.trim();
        if item_id.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        with_busy_retry(|| async {
            sqlx::query(
                r#"INSERT INTO emby_path_cache (item_id, path_115, updated_at)
                   VALUES (?, ?, ?)
                   ON CONFLICT(item_id) DO UPDATE SET
                     path_115 = excluded.path_115,
                     updated_at = excluded.updated_at"#,
            )
            .bind(item_id)
            .bind(path_115)
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Upsert an Emby item -> 115 path / source mapping in `emby_path_cache`.
    pub async fn upsert_emby_path_cache(&self, item_id: &str, path_or_source: &str) -> Result<()> {
        self.set_emby_path_cache(item_id, path_or_source).await
    }

    pub async fn delete_emby_path_cache(&self, item_id: &str) -> Result<u64> {
        let item_id = item_id.trim();
        if item_id.is_empty() {
            return Ok(0);
        }
        with_busy_retry(|| async {
            let res = sqlx::query("DELETE FROM emby_path_cache WHERE item_id = ?")
                .bind(item_id)
                .execute(self.pool())
                .await
                .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn clear_emby_path_cache(&self) -> Result<u64> {
        with_busy_retry(|| async {
            let res = sqlx::query("DELETE FROM emby_path_cache")
                .execute(self.pool())
                .await
                .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn count_emby_path_cache(&self) -> Result<i64> {
        let (cnt,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM emby_path_cache")
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        Ok(cnt)
    }

    // -------------------------------------------------------------------------
    // Media Segments Extended, Season Intro Marks, Circuit State & Backfill Queue
    // -------------------------------------------------------------------------

    pub async fn replace_item_media_segments(
        &self,
        item_id: &str,
        segments: &[MediaSegmentRow],
    ) -> Result<()> {
        let item_id = item_id.trim();
        if item_id.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            sqlx::query("DELETE FROM media_segments WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            for seg in segments {
                let checked_at = if seg.checked_at.trim().is_empty() {
                    now.clone()
                } else {
                    seg.checked_at.clone()
                };
                sqlx::query(
                    r#"INSERT INTO media_segments
                       (item_id, segment_type, series_id, series_key, series_name, episode_name,
                        imdb_id, tmdb_id, season_number, episode_number, start_ms, end_ms,
                        source, confidence, status, anomaly_reason, checked_at, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )
                .bind(item_id)
                .bind(seg.segment_type.trim().to_ascii_lowercase())
                .bind(&seg.series_id)
                .bind(&seg.series_key)
                .bind(&seg.series_name)
                .bind(&seg.episode_name)
                .bind(&seg.imdb_id)
                .bind(seg.tmdb_id)
                .bind(seg.season_number)
                .bind(seg.episode_number)
                .bind(seg.start_ms)
                .bind(seg.end_ms)
                .bind(&seg.source)
                .bind(seg.confidence)
                .bind(&seg.status)
                .bind(&seg.anomaly_reason)
                .bind(&checked_at)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Batch-fetch media segments for a slice of Emby `item_id`s using chunked `IN (...)`
    /// queries (safely chunked at 500 unique items to stay well below SQLite's bind-parameter limit
    /// and eliminate N+1 SQL in Emby proxy responses).
    pub async fn list_media_segments_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<MediaSegmentRow>>> {
        let mut out: HashMap<String, Vec<MediaSegmentRow>> = HashMap::new();
        let mut seen = BTreeSet::new();
        let mut unique: Vec<&str> = Vec::with_capacity(item_ids.len());
        for raw in item_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                unique.push(trimmed);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }
        for chunk in unique.chunks(500) {
            let mut qb =
                QueryBuilder::<Sqlite>::new("SELECT * FROM media_segments WHERE item_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(") ORDER BY item_id ASC, start_ms ASC, id ASC");
            let rows: Vec<MediaSegmentRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for r in rows {
                out.entry(r.item_id.clone()).or_default().push(r);
            }
        }
        Ok(out)
    }

    pub async fn list_media_segments_by_item_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<MediaSegmentRow>>> {
        self.list_media_segments_for_items(item_ids).await
    }

    pub async fn get_media_segments_by_tmdb_episode(
        &self,
        tmdb_id: i64,
        season_number: i64,
        episode_number: i64,
    ) -> Result<Vec<MediaSegmentRow>> {
        if tmdb_id <= 0 || season_number <= 0 || episode_number <= 0 {
            return Ok(Vec::new());
        }
        sqlx::query_as(
            r#"SELECT * FROM media_segments
               WHERE tmdb_id = ? AND season_number = ? AND episode_number = ? AND status = 'ok'
               ORDER BY start_ms ASC, id ASC
               LIMIT 16"#,
        )
        .bind(tmdb_id)
        .bind(season_number)
        .bind(episode_number)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn query_media_segments(
        &self,
        q: &MediaSegmentQuery,
    ) -> Result<(Vec<MediaSegmentRow>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(st) = q
                .status
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty() && s != "all")
            {
                qb.push(" AND status = ");
                qb.push_bind(st);
            }
            if let Some(needle) = q.query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{needle}%");
                qb.push(" AND (series_name LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR episode_name LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR item_id LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR series_key LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR imdb_id LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM media_segments");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let limit = q.limit.unwrap_or(50).clamp(1, 200);
        let offset = q.offset.unwrap_or(0).max(0);
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM media_segments");
        push_where(&mut qb);
        qb.push(" ORDER BY updated_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<MediaSegmentRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    pub async fn get_media_segment_stats(&self) -> Result<MediaSegmentStats> {
        let (total, ok, missing, anomaly): (i64, i64, i64, i64) = sqlx::query_as(
            r#"SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN status = 'ok' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN status = 'missing' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN status = 'anomaly' THEN 1 ELSE 0 END), 0)
               FROM media_segments"#,
        )
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        let (manual_marks,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM media_season_intro_marks")
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?;
        let (pending_queue,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM segment_backfill_queue WHERE status IN ('pending', 'processing')",
        )
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(MediaSegmentStats {
            total_segments: total,
            ok_count: ok,
            missing_count: missing,
            anomaly_count: anomaly,
            manual_marks,
            pending_queue,
        })
    }

    pub async fn upsert_season_intro_mark(&self, mark: &MediaSeasonIntroMarkRow) -> Result<i64> {
        let mut series_key = mark.series_key.trim().to_string();
        if series_key.is_empty() && mark.tmdb_id > 0 {
            series_key = format!("tmdb:{}", mark.tmdb_id);
        }
        if series_key.is_empty() {
            return Err(HexError::InvalidInput(
                "series_key or tmdb_id is required".into(),
            ));
        }
        let from_episode = mark.from_episode.max(1);
        let intro_start_ms = mark.intro_start_ms.max(0);
        if mark.intro_end_ms <= intro_start_ms {
            return Err(HexError::InvalidInput(
                "intro_end_ms must be greater than intro_start_ms".into(),
            ));
        }
        let now = now_iso();
        let (id,): (i64,) = sqlx::query_as(
            r#"INSERT INTO media_season_intro_marks
               (series_key, series_name, tmdb_id, season_number, from_episode,
                intro_start_ms, intro_end_ms, note, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(series_key, season_number, from_episode) DO UPDATE SET
                 series_name = excluded.series_name,
                 tmdb_id = excluded.tmdb_id,
                 intro_start_ms = excluded.intro_start_ms,
                 intro_end_ms = excluded.intro_end_ms,
                 note = excluded.note,
                 updated_at = excluded.updated_at
               RETURNING id"#,
        )
        .bind(&series_key)
        .bind(&mark.series_name)
        .bind(mark.tmdb_id)
        .bind(mark.season_number)
        .bind(from_episode)
        .bind(intro_start_ms)
        .bind(mark.intro_end_ms)
        .bind(&mark.note)
        .bind(&now)
        .bind(&now)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(id)
    }

    pub async fn list_season_intro_marks(&self) -> Result<Vec<MediaSeasonIntroMarkRow>> {
        sqlx::query_as(
            "SELECT * FROM media_season_intro_marks ORDER BY updated_at DESC, season_number ASC, from_episode ASC",
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn delete_season_intro_mark(&self, id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM media_season_intro_marks WHERE id = ?")
            .bind(id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn match_season_intro_mark(
        &self,
        series_keys: &[String],
        tmdb_id: i64,
        season_number: i64,
        episode_number: i64,
    ) -> Result<Option<MediaSeasonIntroMarkRow>> {
        if season_number <= 0 || episode_number <= 0 {
            return Ok(None);
        }
        let mut seen = BTreeSet::new();
        let mut clean_keys: Vec<&str> = Vec::with_capacity(series_keys.len());
        for raw in series_keys {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                clean_keys.push(trimmed);
            }
        }
        if clean_keys.is_empty() && tmdb_id <= 0 {
            return Ok(None);
        }
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT * FROM media_season_intro_marks WHERE season_number = ",
        );
        qb.push_bind(season_number);
        qb.push(" AND from_episode <= ");
        qb.push_bind(episode_number);
        qb.push(" AND (");
        if tmdb_id > 0 {
            qb.push("tmdb_id = ");
            qb.push_bind(tmdb_id);
            if !clean_keys.is_empty() {
                qb.push(" OR ");
            }
        }
        if !clean_keys.is_empty() {
            qb.push("series_key IN (");
            let mut sep = qb.separated(", ");
            for key in &clean_keys {
                sep.push_bind(*key);
            }
            sep.push_unseparated(")");
        }
        qb.push(") ORDER BY from_episode DESC, updated_at DESC LIMIT 1");
        qb.build_query_as()
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    // -------------------------------------------------------------------------
    // Emby User Accounts & Groups Batch Lookups (Wave-2 Host API Support)
    // -------------------------------------------------------------------------

    /// Updates `emby_user_accounts.enabled` for a host-synced user when the host soft-deletes
    /// or restores the account (returns affected row count).
    pub async fn set_emby_user_account_enabled(
        &self,
        emby_user_id: &str,
        enabled: bool,
    ) -> Result<u64> {
        let trimmed = emby_user_id.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE emby_user_accounts SET enabled = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(if enabled { 1_i64 } else { 0_i64 })
        .bind(&now)
        .bind(trimmed)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Transactionally purges Hexgate shadow/extension rows owned by a permanently deleted host
    /// user while keeping multi-voter media requests intact for remaining voters.
    pub async fn purge_deleted_host_user(
        &self,
        user_id: &str,
    ) -> Result<PurgeDeletedHostUserOutcome> {
        let trimmed = user_id.trim();
        if trimmed.is_empty() {
            return Ok(PurgeDeletedHostUserOutcome::default());
        }
        let now = now_iso();
        let mut tx = self.pool().begin().await.map_err(db_err)?;

        let accounts_deleted = sqlx::query("DELETE FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(trimmed)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();

        let group_memberships_deleted =
            sqlx::query("DELETE FROM emby_user_group_members WHERE user_id = ?")
                .bind(trimmed)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();

        let policy_key = crate::repos_media_requests::user_media_request_policy_key(trimmed);
        let request_policies_deleted =
            sqlx::query("DELETE FROM media_request_group_policies WHERE group_id = ?")
                .bind(&policy_key)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();

        let affected_request_ids: Vec<(i64,)> = sqlx::query_as(
            "SELECT DISTINCT request_id FROM media_request_votes WHERE lux_user_id = ?",
        )
        .bind(trimmed)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let request_votes_deleted =
            sqlx::query("DELETE FROM media_request_votes WHERE lux_user_id = ?")
                .bind(trimmed)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();

        let mut requests_cancelled = 0_u64;
        for (request_id,) in affected_request_ids {
            let remaining: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM media_request_votes WHERE request_id = ?")
                    .bind(request_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?;
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM media_requests WHERE id = ?")
                    .bind(request_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;
            if let Some(status) = status {
                if status == "pending" && remaining == 0 {
                    sqlx::query(
                        "UPDATE media_requests SET status = 'cancelled', requester_count = 0, updated_at = ? WHERE id = ?",
                    )
                    .bind(&now)
                    .bind(request_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    requests_cancelled += 1;
                } else {
                    sqlx::query(
                        "UPDATE media_requests SET requester_count = ?, updated_at = ? WHERE id = ?",
                    )
                    .bind(remaining)
                    .bind(&now)
                    .bind(request_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }
            }
        }

        tx.commit().await.map_err(db_err)?;
        Ok(PurgeDeletedHostUserOutcome {
            accounts_deleted,
            group_memberships_deleted,
            request_policies_deleted,
            request_votes_deleted,
            requests_cancelled,
        })
    }

    pub async fn get_emby_users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, EmbyUserAccountRow>> {
        let mut out = HashMap::new();
        let mut seen = BTreeSet::new();
        let mut unique: Vec<&str> = Vec::with_capacity(user_ids.len());
        for raw in user_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                unique.push(trimmed);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT * FROM emby_user_accounts WHERE emby_user_id IN (",
            );
            let mut sep = qb.separated(", ");
            for uid in chunk {
                sep.push_bind(*uid);
            }
            sep.push_unseparated(")");
            let rows: Vec<EmbyUserAccountRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for row in rows {
                out.insert(row.emby_user_id.clone(), row);
            }
        }
        Ok(out)
    }

    pub async fn primary_group_ids_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, String>> {
        let mut out = HashMap::new();
        let mut seen = BTreeSet::new();
        let mut unique: Vec<&str> = Vec::with_capacity(user_ids.len());
        for raw in user_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                unique.push(trimmed);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT user_id, group_id FROM emby_user_group_members WHERE user_id IN (",
            );
            let mut sep = qb.separated(", ");
            for uid in chunk {
                sep.push_bind(*uid);
            }
            sep.push_unseparated(") ORDER BY user_id ASC, created_at ASC, group_id ASC");
            let rows: Vec<(String, String)> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for (uid, gid) in rows {
                out.entry(uid).or_insert(gid);
            }
        }
        Ok(out)
    }

    // --- Segment Source Circuit Breaker State ---

    pub async fn get_segment_circuit_state(
        &self,
        source: &str,
    ) -> Result<Option<SegmentSourceCircuitStateRow>> {
        sqlx::query_as("SELECT * FROM segment_source_circuit_state WHERE source = ?")
            .bind(source.trim().to_ascii_lowercase())
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_segment_circuit_states(&self) -> Result<Vec<SegmentSourceCircuitStateRow>> {
        sqlx::query_as("SELECT * FROM segment_source_circuit_state ORDER BY source ASC")
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn upsert_segment_circuit_state(
        &self,
        st: &SegmentSourceCircuitStateRow,
    ) -> Result<()> {
        let source = st.source.trim().to_ascii_lowercase();
        if source.is_empty() {
            return Err(HexError::InvalidInput("source is required".into()));
        }
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO segment_source_circuit_state
               (source, category, consecutive_failures, open_until, last_error,
                last_status_code, last_failure_at, last_success_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(source) DO UPDATE SET
                 category = excluded.category,
                 consecutive_failures = excluded.consecutive_failures,
                 open_until = excluded.open_until,
                 last_error = excluded.last_error,
                 last_status_code = excluded.last_status_code,
                 last_failure_at = excluded.last_failure_at,
                 last_success_at = excluded.last_success_at,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&source)
        .bind(&st.category)
        .bind(st.consecutive_failures)
        .bind(&st.open_until)
        .bind(&st.last_error)
        .bind(st.last_status_code)
        .bind(&st.last_failure_at)
        .bind(&st.last_success_at)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn reset_segment_circuit_state(&self, source: &str) -> Result<()> {
        self.upsert_segment_circuit_state(&SegmentSourceCircuitStateRow {
            source: source.trim().to_ascii_lowercase(),
            ..Default::default()
        })
        .await
    }

    /// Atomically read and mutate a `segment_source_circuit_state` row inside a `BEGIN IMMEDIATE`
    /// transaction with busy retry (Go `MediaSegmentStore.UpdateCircuitStateAtomic` parity).
    pub async fn update_segment_circuit_state_atomic<F>(
        &self,
        source_name: &str,
        mutate: F,
    ) -> Result<Option<SegmentSourceCircuitStateRow>>
    where
        F: Fn(Option<&SegmentSourceCircuitStateRow>) -> Option<SegmentSourceCircuitStateRow>
            + Send
            + Sync,
    {
        let source = source_name.trim().to_ascii_lowercase();
        if source.is_empty() {
            return Err(HexError::InvalidInput("source is required".into()));
        }
        let mutate = &mutate;
        with_busy_retry(|| {
            let source = source.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let prev: Option<SegmentSourceCircuitStateRow> = sqlx::query_as(
                    "SELECT * FROM segment_source_circuit_state WHERE source = ? LIMIT 1",
                )
                .bind(&source)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;

                let Some(mut next) = mutate(prev.as_ref()) else {
                    tx.commit().await.map_err(db_err)?;
                    return Ok(prev);
                };
                next.source = source.clone();
                if next.updated_at.trim().is_empty() {
                    next.updated_at = now_iso();
                }

                sqlx::query(
                    r#"INSERT INTO segment_source_circuit_state
                       (source, category, consecutive_failures, open_until, last_error,
                        last_status_code, last_failure_at, last_success_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                       ON CONFLICT(source) DO UPDATE SET
                         category = excluded.category,
                         consecutive_failures = excluded.consecutive_failures,
                         open_until = excluded.open_until,
                         last_error = excluded.last_error,
                         last_status_code = excluded.last_status_code,
                         last_failure_at = excluded.last_failure_at,
                         last_success_at = excluded.last_success_at,
                         updated_at = excluded.updated_at"#,
                )
                .bind(&next.source)
                .bind(&next.category)
                .bind(next.consecutive_failures)
                .bind(&next.open_until)
                .bind(&next.last_error)
                .bind(next.last_status_code)
                .bind(&next.last_failure_at)
                .bind(&next.last_success_at)
                .bind(&next.updated_at)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                tx.commit().await.map_err(db_err)?;
                Ok(Some(next))
            }
        })
        .await
    }

    /// Atomically record a segment-source success or failure outcome in `segment_source_circuit_state`.
    /// - On `success = true`: resets `consecutive_failures = 0`, clears `open_until` & `last_error`,
    ///   and stamps `last_success_at`.
    /// - On `success = false`: atomically increments `consecutive_failures`, opens the circuit for
    ///   `cooldown_secs` once `consecutive_failures >= max_failures`, and never shortens an existing
    ///   longer `open_until` window.
    pub async fn record_segment_source_circuit_outcome(
        &self,
        source_name: &str,
        success: bool,
        cooldown_secs: i64,
        max_failures: i64,
    ) -> Result<SegmentSourceCircuitStateRow> {
        self.record_segment_source_circuit_outcome_with_meta(
            source_name,
            success,
            cooldown_secs,
            max_failures,
            "",
            if success { 200 } else { 0 },
            "",
        )
        .await
    }

    /// Extended atomic circuit outcome recorder with optional `category`, `status_code`, and `last_error`.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_segment_source_circuit_outcome_with_meta(
        &self,
        source_name: &str,
        success: bool,
        cooldown_secs: i64,
        max_failures: i64,
        category: &str,
        status_code: i64,
        last_error: &str,
    ) -> Result<SegmentSourceCircuitStateRow> {
        let source = source_name.trim().to_ascii_lowercase();
        if source.is_empty() {
            return Err(HexError::InvalidInput("source is required".into()));
        }
        let threshold = max_failures.max(1);
        let cooldown = cooldown_secs.max(1);
        let cat_owned = category.trim().to_ascii_lowercase();
        let err_owned: String = last_error.trim().chars().take(500).collect();

        let source_for_cb = source.clone();
        let saved = self
            .update_segment_circuit_state_atomic(&source, move |prev| {
                let now = Utc::now();
                let now_str = now.to_rfc3339();
                if success {
                    Some(SegmentSourceCircuitStateRow {
                        source: source_for_cb.clone(),
                        category: String::new(),
                        consecutive_failures: 0,
                        open_until: None,
                        last_error: String::new(),
                        last_status_code: if status_code > 0 { status_code } else { 200 },
                        last_failure_at: prev.and_then(|p| p.last_failure_at.clone()),
                        last_success_at: Some(now_str.clone()),
                        updated_at: now_str,
                    })
                } else {
                    let failures = prev.map_or(1, |p| p.consecutive_failures.max(0) + 1);
                    let mut open_until_dt = if failures >= threshold {
                        Some(now + ChronoDuration::seconds(cooldown))
                    } else {
                        None
                    };
                    let mut eff_cat = cat_owned.clone();
                    // Never shorten an already-active longer cooldown window.
                    if let Some(p) = prev
                        && let Some(ref prev_open) = p.open_until
                        && let Some(prev_dt) = parse_compat_timestamp(prev_open)
                        && prev_dt > now
                        && open_until_dt.is_none_or(|cand| prev_dt > cand)
                    {
                        open_until_dt = Some(prev_dt);
                        if eff_cat.is_empty() && !p.category.is_empty() {
                            eff_cat = p.category.clone();
                        }
                    }
                    Some(SegmentSourceCircuitStateRow {
                        source: source_for_cb.clone(),
                        category: eff_cat,
                        consecutive_failures: failures,
                        open_until: open_until_dt.map(|d| d.to_rfc3339()),
                        last_error: err_owned.clone(),
                        last_status_code: status_code,
                        last_failure_at: Some(now_str.clone()),
                        last_success_at: prev.and_then(|p| p.last_success_at.clone()),
                        updated_at: now_str,
                    })
                }
            })
            .await?;

        saved.ok_or_else(|| {
            HexError::Other("segment_source_circuit_state atomic update returned empty row".into())
        })
    }

    // --- Segment Backfill Queue ---

    pub async fn enqueue_segment_backfill(
        &self,
        job: &SegmentBackfillQueueRow,
        force_reset: bool,
    ) -> Result<()> {
        let item_id = job.item_id.trim();
        if item_id.is_empty() {
            return Err(HexError::InvalidInput("item_id is required".into()));
        }
        let now = now_iso();
        let next_retry = if job.next_retry_at.trim().is_empty() {
            now.clone()
        } else {
            normalize_utc_rfc3339(&job.next_retry_at)
        };
        let status = if job.status.trim().is_empty() {
            "pending"
        } else {
            job.status.trim()
        };

        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let existing: Option<SegmentBackfillQueueRow> =
                sqlx::query_as("SELECT * FROM segment_backfill_queue WHERE item_id = ?")
                    .bind(item_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;

            if let Some(ex) = existing {
                let next_priority = if force_reset && job.priority > 0 {
                    job.priority
                } else {
                    ex.priority.max(job.priority)
                };
                let next_reason =
                    if (force_reset || job.priority > ex.priority) && !job.reason.is_empty() {
                        job.reason.clone()
                    } else {
                        ex.reason
                    };
                let (next_status, next_attempts, next_err, next_retry_at) = if force_reset {
                    ("pending".to_string(), 0_i64, String::new(), now.clone())
                } else if ex.status == "failed"
                    && parse_compat_timestamp(&ex.next_retry_at).is_none_or(|t| t <= Utc::now())
                {
                    (
                        "pending".to_string(),
                        ex.attempts,
                        ex.last_error,
                        now.clone(),
                    )
                } else {
                    (ex.status, ex.attempts, ex.last_error, ex.next_retry_at)
                };

                sqlx::query(
                    r#"UPDATE segment_backfill_queue
                       SET series_id = CASE WHEN ? <> '' THEN ? ELSE series_id END,
                           series_key = CASE WHEN ? <> '' THEN ? ELSE series_key END,
                           series_name = CASE WHEN ? <> '' THEN ? ELSE series_name END,
                           episode_name = CASE WHEN ? <> '' THEN ? ELSE episode_name END,
                           imdb_id = CASE WHEN ? <> '' THEN ? ELSE imdb_id END,
                           tmdb_id = CASE WHEN ? > 0 THEN ? ELSE tmdb_id END,
                           season_number = CASE WHEN ? > 0 THEN ? ELSE season_number END,
                           episode_number = CASE WHEN ? > 0 THEN ? ELSE episode_number END,
                           reason = ?, priority = ?, status = ?, attempts = ?,
                           next_retry_at = ?, last_error = ?, updated_at = ?
                       WHERE item_id = ?"#,
                )
                .bind(&job.series_id)
                .bind(&job.series_id)
                .bind(&job.series_key)
                .bind(&job.series_key)
                .bind(&job.series_name)
                .bind(&job.series_name)
                .bind(&job.episode_name)
                .bind(&job.episode_name)
                .bind(&job.imdb_id)
                .bind(&job.imdb_id)
                .bind(job.tmdb_id)
                .bind(job.tmdb_id)
                .bind(job.season_number)
                .bind(job.season_number)
                .bind(job.episode_number)
                .bind(job.episode_number)
                .bind(&next_reason)
                .bind(next_priority)
                .bind(&next_status)
                .bind(next_attempts)
                .bind(&next_retry_at)
                .bind(&next_err)
                .bind(&now)
                .bind(item_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            } else {
                sqlx::query(
                    r#"INSERT INTO segment_backfill_queue
                       (item_id, series_id, series_key, series_name, episode_name, imdb_id,
                        tmdb_id, season_number, episode_number, reason, priority, status,
                        attempts, next_retry_at, last_error, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )
                .bind(item_id)
                .bind(&job.series_id)
                .bind(&job.series_key)
                .bind(&job.series_name)
                .bind(&job.episode_name)
                .bind(&job.imdb_id)
                .bind(job.tmdb_id)
                .bind(job.season_number)
                .bind(job.episode_number)
                .bind(if job.reason.is_empty() {
                    "new_item"
                } else {
                    job.reason.as_str()
                })
                .bind(job.priority)
                .bind(status)
                .bind(job.attempts)
                .bind(&next_retry)
                .bind(&job.last_error)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Re-enqueue a `segment_backfill_queue` entry for expired-`missing` negative-cache recheck:
    /// - If no row exists for `item_id`, inserts a fresh `'pending'` row and returns `Ok(true)`.
    /// - If the existing row is `status = 'done'`, resets it to `'pending'` with updated
    ///   `priority`, `next_retry_at`, and `updated_at` and returns `Ok(true)`.
    /// - Never overwrites `'pending'`, `'processing'`, or any other non-`'done'` row; returns `Ok(false)`.
    pub async fn enqueue_segment_backfill_recheck_done(
        &self,
        item_id: &str,
        priority: i32,
    ) -> Result<bool> {
        let item_id = item_id.trim();
        if item_id.is_empty() {
            return Err(HexError::InvalidInput("item_id is required".into()));
        }
        let now = now_iso();
        let prio = i64::from(priority);
        with_busy_retry(|| {
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let existing: Option<(String,)> =
                    sqlx::query_as("SELECT status FROM segment_backfill_queue WHERE item_id = ?")
                        .bind(item_id)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_err)?;

                let enqueued = match existing {
                    None => {
                        sqlx::query(
                            r#"INSERT INTO segment_backfill_queue
                               (item_id, series_id, series_key, series_name, episode_name, imdb_id,
                                tmdb_id, season_number, episode_number, reason, priority, status,
                                attempts, next_retry_at, last_error, created_at, updated_at)
                               VALUES (?, '', '', '', '', '', 0, 0, 0, 'expired_missing_recheck', ?, 'pending', 0, ?, '', ?, ?)"#,
                        )
                        .bind(item_id)
                        .bind(prio)
                        .bind(&now)
                        .bind(&now)
                        .bind(&now)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        true
                    }
                    Some((status,)) if status == "done" => {
                        let res = sqlx::query(
                            r#"UPDATE segment_backfill_queue
                               SET status = 'pending',
                                   reason = 'expired_missing_recheck',
                                   priority = ?,
                                   attempts = 0,
                                   next_retry_at = ?,
                                   last_error = '',
                                   updated_at = ?
                               WHERE item_id = ? AND status = 'done'"#,
                        )
                        .bind(prio)
                        .bind(&now)
                        .bind(&now)
                        .bind(item_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        res.rows_affected() > 0
                    }
                    Some(_) => false,
                };

                tx.commit().await.map_err(db_err)?;
                Ok(enqueued)
            }
        })
        .await
    }

    pub async fn claim_next_segment_backfill(&self) -> Result<Option<SegmentBackfillQueueRow>> {
        let now = now_iso();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let candidate: Option<SegmentBackfillQueueRow> = sqlx::query_as(
                r#"SELECT * FROM segment_backfill_queue
                   WHERE status = 'pending' AND next_retry_at <= ?
                   ORDER BY priority DESC, updated_at ASC
                   LIMIT 1"#,
            )
            .bind(&now)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some(mut job) = candidate else {
                tx.commit().await.map_err(db_err)?;
                return Ok(None);
            };
            let res = sqlx::query(
                "UPDATE segment_backfill_queue SET status = 'processing', attempts = attempts + 1, updated_at = ? WHERE item_id = ? AND status = 'pending'",
            )
            .bind(&now)
            .bind(&job.item_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            if res.rows_affected() != 1 {
                return Ok(None);
            }
            job.status = "processing".to_string();
            job.attempts += 1;
            job.updated_at = now.clone();
            Ok(Some(job))
        })
        .await
    }

    pub async fn complete_segment_backfill(
        &self,
        item_id: &str,
        status: &str,
        last_error: &str,
        next_retry_at: Option<&str>,
    ) -> Result<()> {
        let now = now_iso();
        if let Some(retry) = next_retry_at.map(str::trim).filter(|s| !s.is_empty()) {
            let norm_retry = normalize_utc_rfc3339(retry);
            sqlx::query(
                "UPDATE segment_backfill_queue SET status = ?, last_error = ?, next_retry_at = ?, updated_at = ? WHERE item_id = ?",
            )
            .bind(status)
            .bind(last_error)
            .bind(&norm_retry)
            .bind(&now)
            .bind(item_id.trim())
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        } else {
            sqlx::query(
                "UPDATE segment_backfill_queue SET status = ?, last_error = ?, updated_at = ? WHERE item_id = ?",
            )
            .bind(status)
            .bind(last_error)
            .bind(&now)
            .bind(item_id.trim())
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    pub async fn recover_stale_segment_backfill(&self, older_than_secs: i64) -> Result<u64> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let cutoff = (now - ChronoDuration::seconds(older_than_secs.max(60))).to_rfc3339();
        let res = sqlx::query(
            "UPDATE segment_backfill_queue SET status = 'pending', next_retry_at = ?, updated_at = ? WHERE status = 'processing' AND updated_at < ?",
        )
        .bind(&now_str)
        .bind(&now_str)
        .bind(&cutoff)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_segment_backfill_queue(
        &self,
        limit: i64,
    ) -> Result<Vec<SegmentBackfillQueueRow>> {
        sqlx::query_as(
            r#"SELECT * FROM segment_backfill_queue
               ORDER BY CASE status WHEN 'processing' THEN 0 WHEN 'pending' THEN 1 WHEN 'failed' THEN 2 ELSE 3 END,
                        priority DESC, updated_at DESC
               LIMIT ?"#,
        )
        .bind(limit.clamp(1, 200))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    #[tokio::test]
    async fn d1_p1_2_enqueue_segment_backfill_recheck_done_respects_status_guards() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // 1. Non-existent item -> inserts 'pending' and returns true.
        assert!(
            store
                .enqueue_segment_backfill_recheck_done("ep-new", 80)
                .await
                .unwrap()
        );
        let row_new: SegmentBackfillQueueRow =
            sqlx::query_as("SELECT * FROM segment_backfill_queue WHERE item_id = 'ep-new'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row_new.status, "pending");
        assert_eq!(row_new.priority, 80);

        // 2. Existing 'pending' row -> MUST NOT overwrite priority or status, returns false.
        assert!(
            !store
                .enqueue_segment_backfill_recheck_done("ep-new", 10)
                .await
                .unwrap()
        );
        let row_still_pending: SegmentBackfillQueueRow =
            sqlx::query_as("SELECT * FROM segment_backfill_queue WHERE item_id = 'ep-new'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row_still_pending.status, "pending");
        assert_eq!(row_still_pending.priority, 80);

        // 3. Existing 'processing' row -> MUST NOT overwrite status/priority, returns false.
        let claimed = store.claim_next_segment_backfill().await.unwrap().unwrap();
        assert_eq!(claimed.item_id, "ep-new");
        assert_eq!(claimed.status, "processing");
        assert!(
            !store
                .enqueue_segment_backfill_recheck_done("ep-new", 100)
                .await
                .unwrap()
        );
        let row_still_proc: SegmentBackfillQueueRow =
            sqlx::query_as("SELECT * FROM segment_backfill_queue WHERE item_id = 'ep-new'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row_still_proc.status, "processing");
        assert_eq!(row_still_proc.priority, 80);

        // 4. Mark 'done' -> recheck_done MUST reset to 'pending', update priority/updated_at, and return true.
        store
            .complete_segment_backfill("ep-new", "done", "", None)
            .await
            .unwrap();
        sqlx::query("UPDATE segment_backfill_queue SET updated_at = '2020-01-01T00:00:00Z' WHERE item_id = 'ep-new'")
            .execute(store.pool())
            .await
            .unwrap();

        assert!(
            store
                .enqueue_segment_backfill_recheck_done("ep-new", 95)
                .await
                .unwrap()
        );
        let row_requeued: SegmentBackfillQueueRow =
            sqlx::query_as("SELECT * FROM segment_backfill_queue WHERE item_id = 'ep-new'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row_requeued.status, "pending");
        assert_eq!(row_requeued.priority, 95);
        assert_eq!(row_requeued.attempts, 0);
        assert_ne!(row_requeued.updated_at, "2020-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn wave27_d1_upsert_emby_shadow_episodes_batch_preserves_multi_episode_across_500_boundary()
     {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Database::open(&dir.path().join("shadow_multi_ep.db"))
            .await
            .unwrap();
        let store = db.store();

        // 499 single-episode items + 2 rows sharing `item_id = "ep-multi"` crossing index 499..500.
        let mut rows = Vec::with_capacity(502);
        for i in 1..=499_i64 {
            rows.push(EmbyShadowEpisodeRow {
                item_id: format!("single-{i}"),
                series_id: "series-1".into(),
                series_name: "Test Show".into(),
                tmdb_id: 9001,
                season_number: 1,
                episode_number: i,
                path: format!("/tv/S01E{i:03}.mkv"),
                seen_at: "2026-12-27T00:00:00Z".into(),
                ..Default::default()
            });
        }
        rows.push(EmbyShadowEpisodeRow {
            item_id: "ep-multi".into(),
            series_id: "series-1".into(),
            series_name: "Test Show".into(),
            tmdb_id: 9001,
            season_number: 2,
            episode_number: 1,
            path: "/tv/S02E01-E02.mkv".into(),
            seen_at: "2026-12-27T00:00:00Z".into(),
            ..Default::default()
        });
        rows.push(EmbyShadowEpisodeRow {
            item_id: "ep-multi".into(),
            series_id: "series-1".into(),
            series_name: "Test Show".into(),
            tmdb_id: 9001,
            season_number: 2,
            episode_number: 2,
            path: "/tv/S02E01-E02.mkv".into(),
            seen_at: "2026-12-27T00:00:00Z".into(),
            ..Default::default()
        });

        let written = store
            .upsert_emby_shadow_episodes_batch(&rows)
            .await
            .unwrap();
        assert_eq!(written, 501);
        let (multi_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM emby_shadow_episodes WHERE item_id = 'ep-multi'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(
            multi_count, 2,
            "multi-episode file crossing 500-row batch boundary must keep all episodes intact"
        );
    }

    #[tokio::test]
    async fn set_enabled_and_purge_deleted_host_user_cleans_shadow_and_orphaned_requests() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Database::connect(&dir.path().join("hex.db"))
            .await
            .unwrap();
        let store = db.store();

        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, enabled) VALUES ('u-del', 'alice', 1), ('u-keep', 'bob', 1)",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_group_members (group_id, user_id) VALUES ('g1', 'u-del'), ('g1', 'u-keep')",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_request_group_policies (group_id, mode) VALUES ('user:u-del', 'auto')",
        )
        .execute(store.pool())
        .await
        .unwrap();

        // Request 1: only voted by u-del (pending) -> should be cancelled when u-del is purged.
        sqlx::query(
            "INSERT INTO media_requests (id, kind, tmdb_id, title, status, first_requester_user_id, requester_count) VALUES (1, 'movie', 101, 'Solo Movie', 'pending', 'u-del', 1)",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_request_votes (request_id, lux_user_id, lux_username) VALUES (1, 'u-del', 'alice')",
        )
        .execute(store.pool())
        .await
        .unwrap();

        // Request 2: voted by u-del and u-keep (pending) -> stays pending with requester_count = 1.
        sqlx::query(
            "INSERT INTO media_requests (id, kind, tmdb_id, title, status, first_requester_user_id, requester_count) VALUES (2, 'movie', 102, 'Shared Movie', 'pending', 'u-del', 2)",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_request_votes (request_id, lux_user_id, lux_username) VALUES (2, 'u-del', 'alice'), (2, 'u-keep', 'bob')",
        )
        .execute(store.pool())
        .await
        .unwrap();

        // Soft-delete disables account; restore re-enables it.
        assert_eq!(
            store
                .set_emby_user_account_enabled("u-del", false)
                .await
                .unwrap(),
            1
        );
        let enabled_after_disable: i64 = sqlx::query_scalar(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-del'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(enabled_after_disable, 0);

        assert_eq!(
            store
                .set_emby_user_account_enabled("u-del", true)
                .await
                .unwrap(),
            1
        );
        let enabled_after_restore: i64 = sqlx::query_scalar(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-del'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(enabled_after_restore, 1);

        // Permanent purge removes u-del rows without harming u-keep.
        let outcome = store.purge_deleted_host_user("u-del").await.unwrap();
        assert_eq!(outcome.accounts_deleted, 1);
        assert_eq!(outcome.group_memberships_deleted, 1);
        assert_eq!(outcome.request_policies_deleted, 1);
        assert_eq!(outcome.request_votes_deleted, 2);
        assert_eq!(outcome.requests_cancelled, 1);

        let (req1_status, req1_count): (String, i64) =
            sqlx::query_as("SELECT status, requester_count FROM media_requests WHERE id = 1")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(req1_status, "cancelled");
        assert_eq!(req1_count, 0);

        let (req2_status, req2_count): (String, i64) =
            sqlx::query_as("SELECT status, requester_count FROM media_requests WHERE id = 2")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(req2_status, "pending");
        assert_eq!(req2_count, 1);

        let keep_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM emby_user_accounts WHERE emby_user_id = 'u-keep'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(keep_exists, 1);
    }
}
