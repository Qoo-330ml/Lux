-- `claim_next_scan_local_metadata_backfill_page` now drives its cursor scan from
-- `media_sources(filesystem_entry_id)` (already uniquely indexed and ~6x smaller
-- than `filesystem_entries`) joined to `filesystem_entries(id)` PK, making this
-- 54 MB partial index redundant.
DROP INDEX IF EXISTS idx_filesystem_entries_local_metadata_backfill;
