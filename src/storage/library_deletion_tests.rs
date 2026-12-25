use super::*;

#[test]
fn deletion_batch_sizes_are_backend_specific_and_bounded() {
    let sqlite_media = resolve_library_deletion_batch_size(
        DatabaseBackend::Sqlite,
        LibraryDeletionBatch::MediaItems,
    );
    let postgres_media = resolve_library_deletion_batch_size(
        DatabaseBackend::Postgres,
        LibraryDeletionBatch::MediaItems,
    );
    assert_eq!(sqlite_media, SQLITE_MEDIA_ITEM_DELETION_BATCH);
    assert_eq!(postgres_media, POSTGRES_MEDIA_ITEM_DELETION_BATCH);
    assert!(postgres_media > sqlite_media);
    assert!(
        sqlite_media >= 500,
        "SQLite must keep its bounded write lock"
    );
    assert_eq!(
        resolve_library_deletion_batch_size(
            DatabaseBackend::Sqlite,
            LibraryDeletionBatch::FilesystemEntries
        ),
        SQLITE_FILESYSTEM_ENTRY_DELETION_BATCH
    );
    assert_eq!(
        resolve_library_deletion_batch_size(
            DatabaseBackend::Postgres,
            LibraryDeletionBatch::ScanManifestEntries
        ),
        SCAN_ROW_DELETION_BATCH
    );
    assert_eq!(
        resolve_library_deletion_batch_size(
            DatabaseBackend::Postgres,
            LibraryDeletionBatch::ScanJobs
        ),
        JOB_ROW_DELETION_BATCH
    );
    for batch in [
        LibraryDeletionBatch::MediaItems,
        LibraryDeletionBatch::FilesystemEntries,
        LibraryDeletionBatch::StrmProbeJobs,
        LibraryDeletionBatch::ScanManifestDeltas,
        LibraryDeletionBatch::ScanManifestEntries,
        LibraryDeletionBatch::ScanManifestDirectories,
        LibraryDeletionBatch::ScanManifestSeenPaths,
        LibraryDeletionBatch::ScanManifestRoots,
        LibraryDeletionBatch::ScanManifests,
        LibraryDeletionBatch::ScanJobTargets,
        LibraryDeletionBatch::ScanJobPaths,
        LibraryDeletionBatch::ReconciliationEntries,
        LibraryDeletionBatch::ScanJobFileChanges,
        LibraryDeletionBatch::ScanJobProcessedMediaItems,
        LibraryDeletionBatch::ScanJobEvents,
        LibraryDeletionBatch::ScanLocalMetadataBatches,
        LibraryDeletionBatch::ScanJobs,
    ] {
        for backend in [DatabaseBackend::Sqlite, DatabaseBackend::Postgres] {
            let size = resolve_library_deletion_batch_size(backend, batch);
            assert!(size > 0, "{batch:?} must delete at least one row per batch");
            assert!(
                size <= POSTGRES_MEDIA_ITEM_DELETION_BATCH,
                "{batch:?} holds the write lock for too long"
            );
        }
    }
}

#[test]
fn deletion_durability_pragmas_are_sqlite_only_and_restored() {
    assert!(deletion_durability_pragmas(DatabaseBackend::Postgres).is_empty());
    assert!(deletion_restore_pragmas(DatabaseBackend::Postgres).is_empty());
    assert_eq!(
        deletion_durability_pragmas(DatabaseBackend::Sqlite),
        [
            "PRAGMA synchronous = NORMAL",
            "PRAGMA wal_autocheckpoint = 20000"
        ]
    );
    assert_eq!(
        deletion_restore_pragmas(DatabaseBackend::Sqlite),
        [
            "PRAGMA synchronous = FULL",
            "PRAGMA wal_autocheckpoint = 1000"
        ]
    );
}
