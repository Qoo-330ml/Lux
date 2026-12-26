use crate::{
    application::{
        admin_cache,
        admin_events::{AdminEventHub, AdminEventScope},
        background_loop::BackgroundLoopHandle,
        catalog::CatalogService,
        home::HomeService,
        item_merge::{IDENTITY_MERGE_GROUP_BUDGET, IdentityMergeReport, ItemMergeService},
    },
    observability::logs::{LogStore, NewAuditLogEvent},
    storage::Database,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

/// Coalescing window after a storage outbox write or scan completion before sweeping for duplicate
/// identities.
const IDENTITY_MERGE_COALESCE_DELAY: Duration = Duration::from_secs(10);
const IDENTITY_MERGE_RETRY_INTERVAL: Duration = Duration::from_secs(300);
/// Pause between consecutive passes while a large backfill is still producing merges.
const IDENTITY_MERGE_DRAIN_PAUSE: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(crate) struct IdentityMergeWorker {
    worker: BackgroundLoopHandle,
}

impl IdentityMergeWorker {
    pub(crate) fn start(
        database: Database,
        home: Option<HomeService>,
        catalog: Option<CatalogService>,
        admin_events: AdminEventHub,
        config_dir: PathBuf,
        notify: Arc<Notify>,
    ) -> Self {
        Self::start_with_intervals(
            database,
            home,
            catalog,
            admin_events,
            config_dir,
            notify,
            IDENTITY_MERGE_COALESCE_DELAY,
            IDENTITY_MERGE_RETRY_INTERVAL,
            IDENTITY_MERGE_DRAIN_PAUSE,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_intervals(
        database: Database,
        home: Option<HomeService>,
        catalog: Option<CatalogService>,
        admin_events: AdminEventHub,
        config_dir: PathBuf,
        notify: Arc<Notify>,
        coalesce_delay: Duration,
        retry_interval: Duration,
        drain_pause: Duration,
    ) -> Self {
        Self {
            worker: BackgroundLoopHandle::try_spawn("identity_merge", move |shutdown| {
                let database = database.clone();
                let home = home.clone();
                let catalog = catalog.clone();
                let admin_events = admin_events.clone();
                let config_dir = config_dir.clone();
                let notify = Arc::clone(&notify);
                async move {
                    run_identity_merge_worker(
                        database,
                        home,
                        catalog,
                        admin_events,
                        config_dir,
                        notify,
                        coalesce_delay,
                        retry_interval,
                        drain_pause,
                        shutdown,
                    )
                    .await
                }
            }),
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.worker.shutdown().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_identity_merge_worker(
    database: Database,
    home: Option<HomeService>,
    catalog: Option<CatalogService>,
    admin_events: AdminEventHub,
    config_dir: PathBuf,
    notify: Arc<Notify>,
    coalesce_delay: Duration,
    retry_interval: Duration,
    drain_pause: Duration,
    mut shutdown_receiver: watch::Receiver<bool>,
) {
    let signals = database.outbox_signals();
    let service = ItemMergeService::new(database.clone());
    let mut last_watermarks: HashMap<String, [i64; 9]> = HashMap::new();
    let mut force_full_pass = false;
    let mut scoped_libraries: Option<Vec<String>> = None;

    loop {
        if *shutdown_receiver.borrow() {
            return;
        }
        let mut drained = false;
        let mut had_error = false;
        let mut pass_report = IdentityMergeReport::default();

        if force_full_pass {
            force_full_pass = false;
            scoped_libraries = None;
            match service
                .merge_identity_duplicates(None, IDENTITY_MERGE_GROUP_BUDGET)
                .await
            {
                Ok(report) => {
                    pass_report = report;
                    if report.changed() {
                        drained = true;
                        last_watermarks.clear();
                    } else if let Ok(watermarks) =
                        database.list_library_identity_watermarks(None).await
                    {
                        last_watermarks = watermarks;
                    }
                }
                Err(error) => {
                    had_error = true;
                    tracing::warn!(%error, "automatic media identity merge failed; will retry");
                }
            }
        } else {
            let scope = scoped_libraries.take();
            match database
                .list_library_identity_watermarks(scope.as_deref())
                .await
            {
                Ok(current_watermarks) => {
                    if scope.is_none() {
                        last_watermarks
                            .retain(|library_id, _| current_watermarks.contains_key(library_id));
                    }
                    let mut dirty_libraries: Vec<(String, [i64; 9])> = current_watermarks
                        .into_iter()
                        .filter(|(library_id, watermark)| {
                            last_watermarks.get(library_id) != Some(watermark)
                        })
                        .collect();
                    dirty_libraries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

                    let mut remaining_budget = IDENTITY_MERGE_GROUP_BUDGET;
                    let mut next_drain_libraries: Vec<String> = Vec::new();
                    for (library_id, watermark) in dirty_libraries {
                        if *shutdown_receiver.borrow() {
                            return;
                        }
                        if remaining_budget == 0 {
                            next_drain_libraries.push(library_id);
                            continue;
                        }
                        match library_has_auto_merge_candidates(&database, &library_id).await {
                            Ok(false) => {
                                last_watermarks.insert(library_id, watermark);
                            }
                            Ok(true) => {
                                match service
                                    .merge_identity_duplicates(Some(&library_id), remaining_budget)
                                    .await
                                {
                                    Ok(report) => {
                                        pass_report.groups_merged += report.groups_merged;
                                        pass_report.items_merged += report.items_merged;
                                        pass_report.groups_skipped += report.groups_skipped;
                                        remaining_budget =
                                            remaining_budget.saturating_sub(report.groups_merged);
                                        if report.changed() {
                                            drained = true;
                                            last_watermarks.remove(&library_id);
                                            next_drain_libraries.push(library_id);
                                        } else {
                                            last_watermarks.insert(library_id, watermark);
                                        }
                                    }
                                    Err(error) => {
                                        had_error = true;
                                        tracing::warn!(
                                            %error,
                                            library_id,
                                            "automatic media identity merge failed; will retry"
                                        );
                                        break;
                                    }
                                }
                            }
                            Err(error) => {
                                had_error = true;
                                tracing::warn!(
                                    %error,
                                    library_id,
                                    "automatic media identity merge probe failed; will retry"
                                );
                                break;
                            }
                        }
                    }
                    if !next_drain_libraries.is_empty() {
                        scoped_libraries = Some(next_drain_libraries);
                    }
                }
                Err(error) => {
                    had_error = true;
                    scoped_libraries = scope;
                    tracing::warn!(
                        %error,
                        "automatic media identity merge watermark probe failed; will retry"
                    );
                }
            }
        }

        if pass_report.changed() {
            tracing::info!(
                groups_merged = pass_report.groups_merged,
                items_merged = pass_report.items_merged,
                groups_skipped = pass_report.groups_skipped,
                "merged duplicate media identities"
            );
            admin_cache::invalidate_media_catalog(home.as_ref(), catalog.as_ref());
            admin_events.publish(AdminEventScope::Metadata);
            record_auto_merge_audit_event(&config_dir, &pass_report).await;
        }

        if drained {
            // Keep converging until no duplicate group remains, but yield between passes so a large
            // backfill does not monopolize the database or the background budget.
            tokio::select! {
                _ = tokio::time::sleep(drain_pause) => {}
                _ = shutdown_receiver.changed() => return,
            }
            continue;
        }
        if *shutdown_receiver.borrow() {
            return;
        }
        if had_error {
            tokio::select! {
                _ = notify.notified() => {
                    force_full_pass = true;
                    let _ = signals.take_identity_merge_dirty_libraries();
                }
                () = signals.notified_identity_merge() => {
                    scoped_libraries = signals.take_identity_merge_dirty_libraries();
                }
                _ = tokio::time::sleep(retry_interval) => {}
                _ = shutdown_receiver.changed() => return,
            }
            continue;
        }
        let mut explicit_wake = tokio::select! {
            _ = notify.notified() => true,
            () = signals.notified_identity_merge() => false,
            _ = shutdown_receiver.changed() => return,
        };
        if !coalesce_delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(coalesce_delay) => {}
                _ = shutdown_receiver.changed() => return,
            }
            // Drain permits accumulated during the coalesce window so a burst collapses into
            // the single pass about to start; notifications arriving during the pass remain
            // buffered for the next iteration.
            tokio::select! {
                biased;
                _ = notify.notified() => {
                    explicit_wake = true;
                }
                _ = std::future::ready(()) => {}
            }
            tokio::select! {
                biased;
                () = signals.notified_identity_merge() => {}
                _ = std::future::ready(()) => {}
            }
        }
        if explicit_wake {
            force_full_pass = true;
            let _ = signals.take_identity_merge_dirty_libraries();
        } else {
            scoped_libraries = signals.take_identity_merge_dirty_libraries();
        }
    }
}

async fn library_has_auto_merge_candidates(
    database: &Database,
    library_id: &str,
) -> Result<bool, crate::storage::StorageError> {
    if !database
        .list_provider_identity_merge_keys_for_library(Some(library_id), None, 1)
        .await?
        .is_empty()
    {
        return Ok(true);
    }
    Ok(!database
        .list_title_identity_merge_keys_for_library(Some(library_id), None, 1)
        .await?
        .is_empty())
}

async fn record_auto_merge_audit_event(config_dir: &Path, report: &IdentityMergeReport) {
    let metadata_json = serde_json::json!({
        "origin": "AUTO",
        "groupsMerged": report.groups_merged,
        "itemsMerged": report.items_merged,
        "groupsSkipped": report.groups_skipped,
    })
    .to_string();
    let event_id = Uuid::now_v7().to_string();
    if let Err(error) = LogStore::new(config_dir)
        .append_audit_event(NewAuditLogEvent {
            id: &event_id,
            actor_user_id: None,
            actor_username: None,
            event_type: "MEDIA_ITEMS_AUTO_MERGED",
            target_type: Some("media_items"),
            target_id: None,
            metadata_json: &metadata_json,
        })
        .await
    {
        tracing::warn!(
            ?error,
            "failed to persist automatic media merge audit event"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;

    use super::IdentityMergeWorker;
    use crate::{application::admin_events::AdminEventHub, storage::test_database};

    #[tokio::test]
    async fn idle_worker_executes_zero_queries_after_initial_pass_and_wakes_on_signal()
    -> Result<(), Box<dyn std::error::Error>> {
        let (temp_dir, database) = test_database().await?;
        let notify = Arc::new(Notify::new());
        let worker = IdentityMergeWorker::start_with_intervals(
            database.clone(),
            None,
            None,
            AdminEventHub::default(),
            temp_dir.path().join("config"),
            notify.clone(),
            Duration::from_millis(25),
            Duration::from_millis(50),
            Duration::from_millis(25),
        );

        tokio::time::sleep(Duration::from_millis(40)).await;
        database.reset_query_count();

        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(
            database.query_count(),
            0,
            "idle identity merge worker must not poll the database on a timer"
        );

        notify.notify_one();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            database.query_count() >= 2,
            "explicit notify must wake the identity merge worker immediately"
        );

        database.reset_query_count();
        database.outbox_signals().notify_writers();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            database.query_count(),
            1,
            "unchanged outbox signal must stop after one lightweight watermark check instead of running full GROUP BY scans"
        );

        database.reset_query_count();
        for _ in 0..5 {
            notify.notify_one();
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            database.query_count() <= 4,
            "rapid explicit notifications must coalesce into one merge pass, ran {} queries",
            database.query_count()
        );

        worker.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn worker_skips_unchanged_libraries_and_merges_only_dirty_library_duplicates()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, library::LibraryKind};

        let (temp_dir, database) = test_database().await?;
        let libraries = LibraryService::new(database.clone());
        let lib_a = libraries
            .create_library("Movies A", LibraryKind::Movie, false)
            .await?;
        let lib_b = libraries
            .create_library("Movies B", LibraryKind::Movie, false)
            .await?;
        let lib_a_id = lib_a.id.to_string();
        let lib_b_id = lib_b.id.to_string();

        for (id, library_id, title, provider) in [
            ("movie-a1", &lib_a_id, "Alpha", r#"{"tmdb":"100"}"#),
            ("movie-b1", &lib_b_id, "Beta", r#"{"tmdb":"200"}"#),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, production_year,
                     provider_ids_json, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 2024, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(id)
            .bind(library_id)
            .bind(title)
            .bind(title.to_lowercase())
            .bind(provider)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_sources (id, item_id, source_kind, is_default, probe_status)
                 VALUES (?, ?, 'LOCAL_FILE', 1, 'PENDING')",
            )
            .bind(format!("src-{id}"))
            .bind(id)
            .execute(database.pool())
            .await?;
        }

        let notify = Arc::new(Notify::new());
        let worker = IdentityMergeWorker::start_with_intervals(
            database.clone(),
            None,
            None,
            AdminEventHub::default(),
            temp_dir.path().join("config"),
            notify,
            Duration::from_millis(20),
            Duration::from_millis(50),
            Duration::from_millis(20),
        );

        // Initial pass fingerprints both libraries and checks them once.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // An unrelated write (image indexing) leaves both library watermarks unchanged, so the
        // worker runs only the single watermark check and zero GROUP BY scans.
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('img-a1', 'movie-a1', 'POSTER', 0, '/poster.jpg')",
        )
        .execute(database.pool())
        .await?;
        database.reset_query_count();
        database.outbox_signals().notify_writers();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            database.query_count(),
            1,
            "image-only mutation must skip all identity-merge GROUP BY scans"
        );

        // Adding a duplicate movie in lib_a and notifying with lib_a's scope merges lib_a cleanly.
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 provider_ids_json, identification_status
             ) VALUES ('movie-a2', ?, 'MOVIE', 'Alpha Copy', 'alpha copy', 2024,
                       '{\"tmdb\":\"100\"}', 'LOCAL_CONFIRMED')",
        )
        .bind(&lib_a_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, is_default, probe_status)
             VALUES ('src-movie-a2', 'movie-a2', 'LOCAL_FILE', 1, 'PENDING')",
        )
        .execute(database.pool())
        .await?;
        database
            .outbox_signals()
            .notify_identity_merge(Some(&lib_a_id));

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let merged: Option<String> = sqlx::query_scalar(
                    "SELECT merged_into_item_id FROM media_items WHERE id = 'movie-a2'",
                )
                .fetch_one(database.pool())
                .await?;
                if merged.as_deref() == Some("movie-a1") {
                    break Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await??;

        // Wait for the follow-up drain pass (and any self-triggered outbox signal from the merge
        // transaction) to settle completely before asserting post-merge steady-state queries.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                database.reset_query_count();
                tokio::time::sleep(Duration::from_millis(80)).await;
                if database.query_count() == 0 {
                    break;
                }
            }
        })
        .await?;
        database.reset_query_count();
        database.outbox_signals().notify_writers();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            database.query_count(),
            1,
            "post-merge settled state must skip GROUP BY scans on unrelated writes"
        );

        worker.shutdown().await;
        Ok(())
    }
}
