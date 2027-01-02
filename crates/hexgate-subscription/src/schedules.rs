//! Schedule obligations, phased movie search schedules, reschedule detection, and
//! on-demand `next_search_at` hibernation (aligned with Go `schedule_obligations.go` & `gap_service.go`).

use std::collections::HashMap;

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use hexgate_core::Result;
use hexgate_db::{
    MediaItemRow, MediaSeasonRow, MovieSearchScheduleRow, Store, SubscriptionActivityRow,
    SubscriptionRow, SubscriptionScheduleObligationRow, SubscriptionWantedItemRow,
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MOVIE_GRACE_DAYS: i64 = 7;
pub const DEFAULT_FUTURE_GRACE_HOURS: i64 = 6;

/// Phased movie search lifecycle: `pending_release -> release_window -> active -> completed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovieSearchPhase {
    PendingRelease,
    ReleaseWindow,
    Active,
    Completed,
}

impl MovieSearchPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PendingRelease => "pending_release",
            Self::ReleaseWindow => "release_window",
            Self::Active => "active",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScheduleSyncReport {
    pub subscription_id: i64,
    pub obligations_upserted: usize,
    pub rescheduled_count: usize,
    pub movie_phase: Option<MovieSearchPhase>,
    pub next_search_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SeasonEpisodeMeta {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    name: String,
}

/// Computes the phased movie search state and on-demand hibernation wakeup timestamp.
pub fn compute_movie_search_phase(
    release_date: &str,
    fulfilled: bool,
    grace_days: i64,
    now: DateTime<Utc>,
) -> (MovieSearchPhase, Option<DateTime<Utc>>) {
    if fulfilled {
        return (MovieSearchPhase::Completed, None);
    }
    let grace = if grace_days <= 0 {
        DEFAULT_MOVIE_GRACE_DAYS
    } else {
        grace_days
    };
    let trimmed = release_date.trim();
    let Some(date_str) = trimmed.get(..10) else {
        return (
            MovieSearchPhase::Active,
            Some(now + ChronoDuration::hours(24)),
        );
    };
    let Ok(rd) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
        return (
            MovieSearchPhase::Active,
            Some(now + ChronoDuration::hours(24)),
        );
    };
    let rd_utc = rd.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let window_start = rd_utc - ChronoDuration::days(grace);
    let window_end = rd_utc + ChronoDuration::days(grace);

    if now < window_start {
        let max_step = now + ChronoDuration::days(7);
        let next = if window_start > max_step {
            max_step
        } else {
            window_start
        };
        return (MovieSearchPhase::PendingRelease, Some(next));
    }
    if now <= window_end {
        return (
            MovieSearchPhase::ReleaseWindow,
            Some(now + ChronoDuration::hours(6)),
        );
    }
    (
        MovieSearchPhase::Active,
        Some(now + ChronoDuration::hours(24)),
    )
}

/// Computes schedule-aware initial `next_search_at` so unreleased media hibernate cleanly
/// without burning source QPS.
pub fn schedule_next_search_at(
    now: DateTime<Utc>,
    kind: &str,
    air_date: &str,
    movie_grace_days: i64,
) -> Option<DateTime<Utc>> {
    let grace = if movie_grace_days <= 0 {
        DEFAULT_MOVIE_GRACE_DAYS
    } else {
        movie_grace_days
    };
    let trimmed = air_date.trim();
    if trimmed.is_empty() {
        return if kind.eq_ignore_ascii_case("movie") {
            None
        } else {
            Some(now)
        };
    }
    let Some(date_str) = trimmed.get(..10) else {
        return Some(now);
    };
    let Ok(parsed) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
        return Some(now);
    };
    let air_utc = parsed.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let target = if kind.eq_ignore_ascii_case("movie") {
        air_utc + ChronoDuration::days(grace)
    } else {
        air_utc + ChronoDuration::hours(DEFAULT_FUTURE_GRACE_HOURS)
    };
    if target < now {
        Some(now)
    } else {
        Some(target)
    }
}

/// Computes the earliest `next_search_at` across all open in-scope wanted units of a subscription.
pub fn compute_subscription_next_search_at(
    media_kind: &str,
    release_date: &str,
    wanted: &[SubscriptionWantedItemRow],
    movie_grace_days: i64,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if media_kind.eq_ignore_ascii_case("movie") {
        let fulfilled = wanted.iter().any(|w| w.in_scope && w.status == "fulfilled");
        let (_, next) = compute_movie_search_phase(release_date, fulfilled, movie_grace_days, now);
        return next;
    }

    let mut earliest: Option<DateTime<Utc>> = None;
    for w in wanted {
        if !w.in_scope || w.status == "fulfilled" || w.status == "skipped" {
            continue;
        }
        if let Some(t) = schedule_next_search_at(now, media_kind, &w.air_date, movie_grace_days) {
            earliest = Some(match earliest {
                Some(cur) if cur <= t => cur,
                _ => t,
            });
        }
    }
    earliest
}

fn build_episode_name_map(seasons: &[MediaSeasonRow]) -> HashMap<(i64, i64), String> {
    let mut map = HashMap::new();
    for s in seasons {
        let eps: Vec<SeasonEpisodeMeta> =
            serde_json::from_str(&s.episodes_json).unwrap_or_default();
        for ep in eps {
            if ep.number > 0 && !ep.name.trim().is_empty() {
                map.insert((s.season_number, ep.number), ep.name.trim().to_owned());
            }
        }
    }
    map
}

/// Synchronizes Stage 1B `subscription_schedule_obligations` (for TV) or `movie_search_schedules`
/// (for movies), automatically recording 24h-deduped `schedule_rescheduled` activities when air dates move.
pub async fn sync_schedule_obligations(
    store: &Store,
    sub: &SubscriptionRow,
    media: &MediaItemRow,
    seasons: &[MediaSeasonRow],
    wanted: &[SubscriptionWantedItemRow],
    movie_grace_days: i64,
    now: DateTime<Utc>,
) -> Result<ScheduleSyncReport> {
    let mut report = ScheduleSyncReport {
        subscription_id: sub.id,
        ..Default::default()
    };
    let grace = if movie_grace_days <= 0 {
        DEFAULT_MOVIE_GRACE_DAYS
    } else {
        movie_grace_days
    };

    if media.kind.eq_ignore_ascii_case("movie") {
        let fulfilled = wanted.iter().any(|w| w.in_scope && w.status == "fulfilled");
        let (phase, next_at) =
            compute_movie_search_phase(&media.release_date, fulfilled, grace, now);
        let (saved, rescheduled) = store
            .upsert_movie_search_schedule(&MovieSearchScheduleRow {
                subscription_id: sub.id,
                media_item_id: media.id,
                release_date: media.release_date.trim().to_owned(),
                phase: phase.as_str().to_owned(),
                grace_days: grace,
                next_search_at: next_at.map(|t| t.to_rfc3339()),
                ..Default::default()
            })
            .await?;
        report.movie_phase = Some(phase);
        report.next_search_at = next_at;
        if rescheduled {
            report.rescheduled_count = 1;
            let _ = store
                .record_subscription_activity(&SubscriptionActivityRow {
                    subscription_id: sub.id,
                    event_type: "schedule_rescheduled".into(),
                    dedupe_key: format!(
                        "movie_resched:{}:{}:{}",
                        sub.id, saved.previous_release_date, saved.release_date
                    ),
                    summary: format!(
                        "电影档期改期：{} → {}（当前阶段：{}）",
                        saved.previous_release_date, saved.release_date, saved.phase
                    ),
                    ..Default::default()
                })
                .await;
        }
        return Ok(report);
    }

    let today_str = now.format("%Y-%m-%d").to_string();
    let ep_names = build_episode_name_map(seasons);
    let mut batch = Vec::new();
    let mut wanted_id_by_key: HashMap<(i64, i64), i64> = HashMap::new();

    for w in wanted {
        if !w.in_scope {
            continue;
        }
        let air_date = w.air_date.trim();
        if air_date.is_empty() {
            continue;
        }
        let air_at = air_date
            .get(..10)
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|dt| dt.and_utc().to_rfc3339());
        let status = if w.status == "fulfilled" {
            "fulfilled"
        } else if air_date <= today_str.as_str() {
            "aired"
        } else {
            "scheduled"
        };
        let key = (w.season_number, w.episode_number);
        wanted_id_by_key.insert(key, w.id);
        batch.push(SubscriptionScheduleObligationRow {
            subscription_id: sub.id,
            media_item_id: media.id,
            season_number: w.season_number,
            episode_number: w.episode_number,
            episode_name: ep_names.get(&key).cloned().unwrap_or_default(),
            air_date: air_date.to_owned(),
            air_at,
            platform: String::new(),
            confidence: "tmdb".into(),
            status: status.into(),
            ..Default::default()
        });
    }

    report.obligations_upserted = batch.len();
    let rescheduled_rows = store
        .upsert_schedule_obligations_batch(sub.id, &batch, "metadata_refresh")
        .await?;
    report.rescheduled_count = rescheduled_rows.len();
    for saved in &rescheduled_rows {
        let key = (saved.season_number, saved.episode_number);
        let _ = store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: sub.id,
                wanted_item_id: wanted_id_by_key.get(&key).copied(),
                event_type: "schedule_rescheduled".into(),
                dedupe_key: format!(
                    "ep_resched:{}:s{}e{}:{}",
                    sub.id, saved.season_number, saved.episode_number, saved.air_date
                ),
                summary: format!(
                    "排播改期 S{:02}E{:02}：{} → {}（累计改期 {} 次）",
                    saved.season_number,
                    saved.episode_number,
                    saved.previous_air_date,
                    saved.air_date,
                    saved.rescheduled_count
                ),
                ..Default::default()
            })
            .await;
    }

    report.next_search_at =
        compute_subscription_next_search_at(&media.kind, &media.release_date, wanted, grace, now);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hexgate_db::Database;

    #[tokio::test]
    async fn syncs_tv_obligations_detects_reschedules_and_hibernates_movies() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

        // 1. Movie far in future -> pending_release hibernating up to 7 days
        let (phase, next) = compute_movie_search_phase("2026-12-25", false, 14, now);
        assert_eq!(phase, MovieSearchPhase::PendingRelease);
        assert_eq!(next, Some(now + ChronoDuration::days(7)));

        // Inside release window -> 6h polling
        let (phase_win, next_win) = compute_movie_search_phase("2026-06-05", false, 14, now);
        assert_eq!(phase_win, MovieSearchPhase::ReleaseWindow);
        assert_eq!(next_win, Some(now + ChronoDuration::hours(6)));

        // Fulfilled -> completed with None next_search_at
        let (phase_done, next_done) = compute_movie_search_phase("2026-06-05", true, 14, now);
        assert_eq!(phase_done, MovieSearchPhase::Completed);
        assert_eq!(next_done, None);

        // 2. TV schedule obligation sync + reschedule detection
        let media = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 50505,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Test Drama".into(),
            original_title: "Test Drama".into(),
            year: 2026,
            status: "Returning Series".into(),
            release_date: "2026-06-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let media_id = store.upsert_media_item(&media).await.unwrap();
        let mut media_saved = media;
        media_saved.id = media_id;

        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub = store.get_subscription(sub_id).await.unwrap().unwrap();

        let mk_w = |ep: i64, air: &str| SubscriptionWantedItemRow {
            id: ep,
            subscription_id: sub_id,
            media_item_id: media_id,
            kind: "tv".into(),
            season_number: 1,
            episode_number: ep,
            in_scope: true,
            air_date: air.into(),
            status: "wanted".into(),
            search_attempts: 0,
            current_file_path: String::new(),
            current_storage_id: String::new(),
            active_info_hash: String::new(),
            emby_synced: false,
            grabbed_at: None,
            fulfilled_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };

        let r1 = sync_schedule_obligations(
            &store,
            &sub,
            &media_saved,
            &[],
            &[mk_w(1, "2026-06-10")],
            14,
            now,
        )
        .await
        .unwrap();
        assert_eq!(r1.obligations_upserted, 1);
        assert_eq!(r1.rescheduled_count, 0);
        // Hibernates until air_date + 6h
        assert_eq!(
            r1.next_search_at,
            Some(Utc.with_ymd_and_hms(2026, 6, 10, 6, 0, 0).unwrap())
        );

        // Air date moves to 2026-06-17 -> reschedule detected + activity written
        let r2 = sync_schedule_obligations(
            &store,
            &sub,
            &media_saved,
            &[],
            &[mk_w(1, "2026-06-17")],
            14,
            now,
        )
        .await
        .unwrap();
        assert_eq!(r2.rescheduled_count, 1);
        let obs = store.list_rescheduled_obligations(10).await.unwrap();
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].previous_air_date, "2026-06-10");
        assert_eq!(obs[0].air_date, "2026-06-17");
    }
}
