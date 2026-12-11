-- Compact 1-row-per-item bitmask storage for settled `READY` local metadata
-- completeness snapshots. Each item previously repeated `item_id` (37B),
-- `input_fingerprint` (32B), and timestamps across 8-12 capability rows
-- (~270 MB on an 89k-item library). In-flight (`PENDING`/`RUNNING`), `FAILED`,
-- `CANCELLED`, or custom-capability rows remain in `item_metadata_completeness`.
CREATE TABLE item_metadata_completeness_snapshots (
    item_id TEXT PRIMARY KEY NOT NULL REFERENCES media_items(id) ON DELETE CASCADE,
    input_fingerprint BYTEA NOT NULL,
    checked_mask BIGINT NOT NULL DEFAULT 0,
    missing_mask BIGINT NOT NULL DEFAULT 0,
    checked_at BIGINT,
    updated_at BIGINT NOT NULL DEFAULT (unixepoch())
) WITH (
    fillfactor = 80,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 2000
);
