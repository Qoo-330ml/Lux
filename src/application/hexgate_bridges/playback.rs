//! Bridge 4: Lux Playback Lifecycle Events -> Hexgate Playback Stats, Active Leases, Detail &
//! Next-Episode Preheating, and Early-Abort Cache Eviction (ADR-056 Phase 3).

use hexgate_db::PlaybackStatEvent;

use crate::application::hexgate::EmbeddedHexgateHandle;

/// Stopping playback within the first 15 seconds (150_000_000 ticks) with a positive position is
/// treated as an aborted/stalled start; evicting the direct URL cache forces the next retry to
/// obtain a fresh cloud CDN URL.
const EARLY_ABORT_MAX_TICKS: i64 = 150_000_000;

/// Schedules a debounced detail-page / PlaybackInfo direct-URL preheat for a Hexgate-managed
/// `.strm` target so the first play resolves straight from cache.
pub(crate) fn schedule_detail_preheat_for_strm(
    hexgate: &EmbeddedHexgateHandle,
    item_id: &str,
    external_url: &str,
    user_id: &str,
    client_ip: &str,
    user_agent: &str,
) {
    let trimmed_url = external_url.trim();
    if item_id.trim().is_empty() || trimmed_url.is_empty() {
        return;
    }
    let system_host = hexgate.state().config.read().system.host.clone();
    if hexgate_server::redirect302::parse_embedded_playback_target(trimmed_url, &system_host)
        .is_none()
    {
        return;
    }

    let state = hexgate.state().clone();
    let item_id_owned = item_id.to_owned();
    let url_owned = trimmed_url.to_owned();
    let user_id_owned = user_id.to_owned();
    let ip_owned = client_ip.to_owned();
    let ua_owned = user_agent.to_owned();

    hexgate
        .state()
        .services
        .playbackstate
        .schedule_detail_preheat(client_ip, item_id, None, move || async move {
            let Some(sf_key) = state.services.playbackstate.try_begin_detail_preheat(
                &item_id_owned,
                &ua_owned,
                &user_id_owned,
            ) else {
                return;
            };
            let ok = hexgate_server::redirect302::preheat_strm_target(
                &state,
                &url_owned,
                &user_id_owned,
                &ua_owned,
                &ip_owned,
            )
            .await;
            if !ok {
                state
                    .services
                    .playbackstate
                    .record_detail_preheat_miss(&item_id_owned);
            }
            state.services.playbackstate.finish_detail_preheat(&sf_key);
        });
}

/// Forwards a Lux playback lifecycle event (`PLAYING`, `PROGRESS`, `PAUSED`, `STOPPED`) into
/// embedded Hexgate:
/// - `PLAYING` / `PROGRESS`: renews the 8-second active playback lease.
/// - `PLAYING`: records `playback_stats` and triggers exact next-episode 115 preheating via
///   `HostCatalogLookup::find_next_episode_source`.
/// - `STOPPED` within `<15s` (`0 < position_ticks < 150_000_000`): evicts cached direct link for
///   that source so the next retry self-heals immediately.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_lux_playback_event_to_hexgate(
    hexgate: &EmbeddedHexgateHandle,
    user_id: &str,
    item_id: &str,
    play_session_id: &str,
    client_ip: &str,
    user_agent: &str,
    state_name: &str,
    position_ticks: i64,
    external_url: Option<&str>,
) {
    let media_key = format!("lux:{item_id}");
    match state_name {
        "PLAYING" | "PROGRESS" => {
            hexgate
                .state()
                .services
                .playbackstate
                .mark_default_lease("lux", &media_key, client_ip, user_agent);
        }
        "STOPPED" => {
            if position_ticks > 0
                && position_ticks < EARLY_ABORT_MAX_TICKS
                && let Some(raw_url) = external_url.filter(|u| !u.trim().is_empty())
            {
                hexgate_server::redirect302::evict_strm_target_direct_cache(
                    hexgate.state(),
                    raw_url,
                );
                tracing::debug!(
                    item_id = %item_id,
                    position_ticks,
                    "evicted Hexgate direct cache after early playback abort (<15s)"
                );
            }
            return;
        }
        _ => return,
    }

    if state_name != "PLAYING" {
        return;
    }

    let event = PlaybackStatEvent {
        at: None,
        source: "lux".to_owned(),
        session_id: play_session_id.to_owned(),
        user_id: user_id.to_owned(),
        item_id: item_id.to_owned(),
        media_key,
        client_ip: client_ip.to_owned(),
        ttl_seconds: None,
    };
    if let Err(err) = hexgate.state().store.record_playback_stat(&event).await {
        tracing::debug!(
            item_id = %item_id,
            error = %err,
            "best-effort Hexgate playback stat forwarding failed"
        );
    }

    // Best-effort exact next-episode preheat using Lux's indexed catalog bridge.
    if let Some(catalog) = hexgate.state().host_catalog() {
        let state = hexgate.state().clone();
        let item_id_owned = item_id.to_owned();
        let user_id_owned = user_id.to_owned();
        let ip_owned = client_ip.to_owned();
        let ua_owned = user_agent.to_owned();
        tokio::spawn(async move {
            let Ok(Some(next_ep)) = catalog.find_next_episode_source(&item_id_owned).await else {
                return;
            };
            let Some(sf_key) = state.services.playbackstate.try_begin_detail_preheat(
                &next_ep.item_id,
                &ua_owned,
                &user_id_owned,
            ) else {
                return;
            };
            let _ = hexgate_server::redirect302::preheat_strm_target(
                &state,
                &next_ep.external_url,
                &user_id_owned,
                &ua_owned,
                &ip_owned,
            )
            .await;
            state.services.playbackstate.finish_detail_preheat(&sf_key);
        });
    }
}
