//! Deletion Loop Bridge (Phase 3): Lux media deletion -> Hexgate cache cleanup & opt-in cloud
//! deletion queue.
//!
//! Safety guarantee (ADR-056): deleting a local `.strm` item in Lux ALWAYS cleans stale direct-URL,
//! `path_pickcodes`, and `remote_file_cache` entries, and **ONLY** enqueues a cloud `pending_deletions`
//! row when Hexgate's `emby.delete_remote_115_enabled` is explicitly enabled (`true`). Cloud files
//! are NEVER deleted by default.

use hexgate_db::PendingDeletionRow;
use time::{Duration as TimeDuration, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::application::hexgate::EmbeddedHexgateHandle;

#[derive(Clone, Debug)]
pub(crate) struct DeletedStrmSource {
    pub(crate) local_path: String,
    pub(crate) external_url: String,
}

/// Cleans Hexgate caches for deleted Lux `.strm` sources and, only when explicitly opted-in via
/// `config.emby.delete_remote_115_enabled`, queues the cloud target into `pending_deletions` with
/// a safety grace window.
pub(crate) async fn on_lux_strm_sources_deleted(
    hexgate: &EmbeddedHexgateHandle,
    deleted_sources: &[DeletedStrmSource],
) {
    if deleted_sources.is_empty() {
        return;
    }
    let (system_host, delete_remote_enabled) = {
        let cfg = hexgate.state().config.read();
        (cfg.system.host.clone(), cfg.emby.delete_remote_115_enabled)
    };
    let store = &hexgate.state().store;

    for source in deleted_sources {
        let raw_url = source.external_url.trim();
        if raw_url.is_empty() {
            continue;
        }
        hexgate_server::redirect302::evict_strm_target_direct_cache(hexgate.state(), raw_url);

        let Some(target) =
            hexgate_server::redirect302::parse_embedded_playback_target(raw_url, &system_host)
        else {
            continue;
        };

        let driver_name = if target.storage.trim().is_empty() {
            "115".to_owned()
        } else {
            target.storage.trim().to_owned()
        };

        // Resolve cached metadata before removing cache rows so an opted-in remote deletion knows
        // the exact file_id / remote_path / size.
        let cached_row = if let Some(pc) = target.pick_code.as_deref().filter(|s| !s.is_empty()) {
            store.get_remote_file_by_pick_code(pc).await.ok().flatten()
        } else if !target.path.trim().is_empty() {
            let norm = hexgate_core::normalize_cloud_path(&target.path);
            store
                .get_remote_file_by_path(&driver_name, &norm)
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        if let Some(pc) = target.pick_code.as_deref().filter(|s| !s.is_empty()) {
            let _ = store.delete_path_pickcode_by_pick_code(pc).await;
        }
        if !target.path.trim().is_empty() {
            let norm = hexgate_core::normalize_cloud_path(&target.path);
            let _ = store.delete_path_pickcode_by_path(&norm).await;
            let _ = store.delete_remote_file_by_path(&driver_name, &norm).await;
        } else if let Some(ref row) = cached_row {
            if !row.path.trim().is_empty() {
                let _ = store.delete_path_pickcode_by_path(&row.path).await;
                let _ = store
                    .delete_remote_file_by_path(&row.driver_name, &row.path)
                    .await;
            }
            if !row.file_id.trim().is_empty() {
                let _ = store
                    .delete_remote_file_by_remote_id(&row.driver_name, &row.file_id)
                    .await;
            }
        }

        if !delete_remote_enabled {
            continue;
        }

        let remote_path = cached_row
            .as_ref()
            .map(|r| r.path.clone())
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| hexgate_core::normalize_cloud_path(&target.path));
        let remote_file_id = cached_row
            .as_ref()
            .map(|r| r.file_id.clone())
            .unwrap_or_default();
        let size_bytes = cached_row.as_ref().map(|r| r.size).unwrap_or(0);
        let eff_driver = cached_row
            .as_ref()
            .map(|r| r.driver_name.clone())
            .filter(|d| !d.trim().is_empty())
            .unwrap_or(driver_name);

        if remote_path.is_empty() && remote_file_id.is_empty() {
            continue;
        }

        let now = OffsetDateTime::now_utc();
        let purge_after = (now + TimeDuration::hours(24))
            .format(&Rfc3339)
            .unwrap_or_default();
        let now_iso = now.format(&Rfc3339).unwrap_or_default();
        let row = PendingDeletionRow {
            id: 0,
            source: "lux_delete".to_owned(),
            driver_name: eff_driver,
            remote_file_id,
            remote_path,
            local_path: source.local_path.clone(),
            size_bytes,
            reason: "Lux 媒体删除同步".to_owned(),
            status: "pending".to_owned(),
            purge_after,
            error_message: String::new(),
            created_at: now_iso.clone(),
            updated_at: now_iso,
        };
        if let Err(err) = store.enqueue_pending_deletion(&row).await {
            tracing::debug!(
                local_path = %source.local_path,
                error = %err,
                "failed to enqueue opted-in Hexgate pending deletion"
            );
        }
    }
}
