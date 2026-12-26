use std::collections::HashMap;

use crate::storage::{
    Database, StorageError, StoredJobActivityItem, StoredLibraryPipelineActivityPage,
    StoredPipelineStageKind,
};

const ACTIVITY_JOB_LIMIT: i64 = 100;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AdminTaskActivity {
    Scan {
        id: String,
        task_type: String,
        library_id: String,
        status: String,
        processed_count: i64,
        total_count: i64,
        processed_media_count: Option<i64>,
        discovery_completed: bool,
        cancel_requested: bool,
        current_item: Option<String>,
        scan_phase: String,
    },
    Metadata {
        id: String,
        task_type: String,
        library_id: Option<String>,
        status: String,
        processed_count: i64,
        total_count: i64,
        cancel_requested: bool,
        current_item: Option<String>,
    },
    Strm {
        id: String,
        library_id: String,
        status: String,
        processed_count: i64,
        total_count: i64,
        cancel_requested: bool,
    },
    Chapter {
        id: String,
        library_id: String,
        status: String,
        processed_count: i64,
        total_count: i64,
        cancel_requested: bool,
        current_item: Option<String>,
    },
    Danmaku {
        id: String,
        library_id: String,
        status: String,
        processed_count: i64,
        total_count: i64,
        cancel_requested: bool,
        current_item: Option<String>,
    },
    Cover {
        id: String,
        library_id: String,
        status: String,
        processed_count: i64,
        total_count: i64,
    },
}

impl AdminTaskActivity {
    fn id(&self) -> &str {
        match self {
            Self::Scan { id, .. }
            | Self::Metadata { id, .. }
            | Self::Strm { id, .. }
            | Self::Chapter { id, .. }
            | Self::Danmaku { id, .. }
            | Self::Cover { id, .. } => id,
        }
    }

    fn status(&self) -> &str {
        match self {
            Self::Scan { status, .. }
            | Self::Metadata { status, .. }
            | Self::Strm { status, .. }
            | Self::Chapter { status, .. }
            | Self::Danmaku { status, .. }
            | Self::Cover { status, .. } => status,
        }
    }
}

pub(crate) async fn list_admin_task_activity(
    database: &Database,
) -> Result<Vec<AdminTaskActivity>, StorageError> {
    let (scan_jobs, metadata_jobs, strm_jobs, chapter_jobs, danmaku_jobs, cover_jobs) = tokio::try_join!(
        database.list_scan_jobs_for_activity(ACTIVITY_JOB_LIMIT),
        database.list_metadata_reidentify_jobs_for_activity(ACTIVITY_JOB_LIMIT),
        database.list_strm_probe_jobs_for_activity(ACTIVITY_JOB_LIMIT),
        database.list_chapter_detection_jobs_for_activity(ACTIVITY_JOB_LIMIT),
        database.list_danmaku_match_jobs_for_activity(ACTIVITY_JOB_LIMIT),
        database.list_library_cover_jobs_for_activity(ACTIVITY_JOB_LIMIT),
    )?;

    let metadata_job_ids = metadata_jobs
        .iter()
        .map(|job| job.id.clone())
        .collect::<Vec<_>>();
    let chapter_job_ids = chapter_jobs
        .iter()
        .map(|(id, ..)| id.clone())
        .collect::<Vec<_>>();
    let danmaku_job_ids = danmaku_jobs
        .iter()
        .map(|(id, ..)| id.clone())
        .collect::<Vec<_>>();

    let (metadata_items, chapter_items, danmaku_items) = tokio::try_join!(
        async {
            if metadata_job_ids.is_empty() {
                Ok(Vec::new())
            } else {
                database
                    .list_current_metadata_reidentify_items(&metadata_job_ids)
                    .await
            }
        },
        async {
            if chapter_job_ids.is_empty() {
                Ok(Vec::new())
            } else {
                database
                    .list_current_chapter_detection_items(&chapter_job_ids)
                    .await
            }
        },
        async {
            if danmaku_job_ids.is_empty() {
                Ok(Vec::new())
            } else {
                database
                    .list_current_danmaku_match_items(&danmaku_job_ids)
                    .await
            }
        },
    )?;

    let metadata_labels = activity_item_labels(metadata_items);
    let chapter_labels = activity_item_labels(chapter_items);
    let danmaku_labels = activity_item_labels(danmaku_items);

    let mut activities = Vec::with_capacity(
        scan_jobs.len()
            + metadata_jobs.len()
            + strm_jobs.len()
            + chapter_jobs.len()
            + danmaku_jobs.len()
            + cover_jobs.len(),
    );

    for job in scan_jobs {
        activities.push(AdminTaskActivity::Scan {
            id: job.id,
            task_type: job.job_type,
            library_id: job.library_id,
            status: job.status,
            processed_count: job.processed_count,
            total_count: job.total_count,
            processed_media_count: job.processed_media_count,
            discovery_completed: job.discovery_completed,
            cancel_requested: job.cancel_requested,
            current_item: job.current_item,
            scan_phase: job.scan_phase,
        });
    }

    for job in metadata_jobs {
        activities.push(AdminTaskActivity::Metadata {
            current_item: metadata_labels.get(&job.id).cloned(),
            id: job.id,
            task_type: job.mode,
            library_id: job.library_id,
            status: job.status,
            processed_count: job.processed_count,
            total_count: job.total_count,
            cancel_requested: job.cancel_requested,
        });
    }

    for (id, library_id, status, processed_count, total_count, cancel_requested) in strm_jobs {
        activities.push(AdminTaskActivity::Strm {
            id,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
        });
    }

    for (id, library_id, status, processed_count, total_count, cancel_requested) in chapter_jobs {
        activities.push(AdminTaskActivity::Chapter {
            current_item: chapter_labels.get(&id).cloned(),
            id,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
        });
    }

    for (id, library_id, status, processed_count, total_count, cancel_requested) in danmaku_jobs {
        activities.push(AdminTaskActivity::Danmaku {
            current_item: danmaku_labels.get(&id).cloned(),
            id,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
        });
    }

    for (id, library_id, status, processed_count, total_count, _) in cover_jobs {
        activities.push(AdminTaskActivity::Cover {
            id,
            library_id,
            status,
            processed_count,
            total_count,
        });
    }

    activities.sort_by(|left, right| {
        right
            .status()
            .cmp(left.status())
            .then_with(|| left.id().cmp(right.id()))
    });
    Ok(activities)
}

fn activity_item_labels(items: Vec<(String, StoredJobActivityItem)>) -> HashMap<String, String> {
    items
        .into_iter()
        .map(|(job_id, item)| (job_id, activity_item_label(&item)))
        .collect()
}

fn activity_item_label(item: &StoredJobActivityItem) -> String {
    if item.item_type != "EPISODE" {
        return item.title.clone();
    }
    let series_title = item
        .series_title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(item.title.as_str());
    let episode_number = item.episode_number.map(|number| format!("E{number:02}"));
    let season_number = item.season_number.map(|number| format!("S{number:02}"));
    let season_episode = match (season_number, episode_number) {
        (Some(season), Some(episode)) => Some(format!("{season}{episode}")),
        (Some(season), None) => Some(season),
        (None, Some(episode)) => Some(episode),
        (None, None) => None,
    };
    [
        Some(series_title.to_owned()),
        season_episode,
        Some(item.title.clone()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AdminLibraryPipelineActivityPage {
    pub(crate) page: i64,
    pub(crate) page_size: i64,
    pub(crate) total_libraries: i64,
    pub(crate) libraries: Vec<AdminLibraryPipelineActivity>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AdminLibraryPipelineActivity {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) stages: Vec<AdminLibraryPipelineStageActivity>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AdminLibraryPipelineStageActivity {
    pub(crate) kind: AdminLibraryPipelineStageKind,
    pub(crate) planned: bool,
    pub(crate) counts: AdminLibraryPipelineStatusCounts,
    pub(crate) recent_activity_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AdminLibraryPipelineStageKind {
    Index,
    LocalMetadata,
    Probe,
    Thumbnail,
    AutomaticMetadata,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AdminLibraryPipelineStatusCounts {
    pub(crate) queued: i64,
    pub(crate) running: i64,
    pub(crate) completed: i64,
    pub(crate) failed: i64,
    pub(crate) cancelled: i64,
}

pub(crate) async fn list_admin_library_pipeline_activity(
    database: &Database,
    page: i64,
    page_size: i64,
) -> Result<AdminLibraryPipelineActivityPage, StorageError> {
    let stored = database
        .list_library_pipeline_activity(page, page_size)
        .await?;
    Ok(map_library_pipeline_activity(stored))
}

fn map_library_pipeline_activity(
    stored: StoredLibraryPipelineActivityPage,
) -> AdminLibraryPipelineActivityPage {
    AdminLibraryPipelineActivityPage {
        page: stored.page,
        page_size: stored.page_size,
        total_libraries: stored.total_libraries,
        libraries: stored
            .libraries
            .into_iter()
            .map(|library| AdminLibraryPipelineActivity {
                id: library.id,
                name: library.name,
                stages: library
                    .stages
                    .into_iter()
                    .map(|stage| AdminLibraryPipelineStageActivity {
                        kind: match stage.kind {
                            StoredPipelineStageKind::Index => AdminLibraryPipelineStageKind::Index,
                            StoredPipelineStageKind::LocalMetadata => {
                                AdminLibraryPipelineStageKind::LocalMetadata
                            }
                            StoredPipelineStageKind::Probe => AdminLibraryPipelineStageKind::Probe,
                            StoredPipelineStageKind::Thumbnail => {
                                AdminLibraryPipelineStageKind::Thumbnail
                            }
                            StoredPipelineStageKind::AutomaticMetadata => {
                                AdminLibraryPipelineStageKind::AutomaticMetadata
                            }
                        },
                        planned: stage.planned,
                        counts: AdminLibraryPipelineStatusCounts {
                            queued: stage.counts.queued,
                            running: stage.counts.running,
                            completed: stage.counts.completed,
                            failed: stage.counts.failed,
                            cancelled: stage.counts.cancelled,
                        },
                        recent_activity_at: stage.recent_activity_at,
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn list_admin_task_activity_uses_one_query_per_family_and_merges_pending_and_running()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind)
             VALUES ('act-lib-1', 'Movies', 'MOVIE'),
                    ('act-lib-2', 'Shows', 'SERIES')",
        )
        .execute(database.pool())
        .await?;

        // Idle case: 6 family queries (one per job table) and zero current-item lookups.
        database.reset_query_count();
        let empty = list_admin_task_activity(&database).await?;
        assert!(empty.is_empty());
        assert_eq!(
            database.query_count(),
            6,
            "idle task activity should execute exactly one query per job family"
        );

        // Seed PENDING, RUNNING, and COMPLETED rows across strm and cover families.
        sqlx::query(
            "INSERT INTO strm_probe_jobs (
                 id, operation_id, library_id, status, concurrency, processed_count, total_count, cancel_requested
             ) VALUES ('strm-run', 'op-1', 'act-lib-1', 'RUNNING', 2, 2, 10, 0),
                      ('strm-pend', 'op-2', 'act-lib-2', 'PENDING', 2, 0, 5, 1),
                      ('strm-done', 'op-3', 'act-lib-1', 'COMPLETED', 2, 5, 5, 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_cover_jobs (id, library_id, status, processed_count, total_count)
             VALUES ('cover-pend', 'act-lib-1', 'PENDING', 0, 1),
                    ('cover-done', 'act-lib-1', 'COMPLETED', 1, 1)",
        )
        .execute(database.pool())
        .await?;

        database.reset_query_count();
        let activities = list_admin_task_activity(&database).await?;
        assert_eq!(
            database.query_count(),
            6,
            "families without current-item tables must not add extra queries"
        );
        assert_eq!(activities.len(), 3);
        assert_eq!(activities[0].id(), "strm-run");
        assert_eq!(activities[0].status(), "RUNNING");
        assert_eq!(activities[1].id(), "cover-pend");
        assert_eq!(activities[1].status(), "PENDING");
        assert_eq!(activities[2].id(), "strm-pend");
        assert_eq!(activities[2].status(), "PENDING");

        database.close().await;
        Ok(())
    }
}
