-- Drop the unused fingerprint stat-lookup index: no query filters by `length(fingerprint) = 25`,
-- and indexing `(size, modified_at, relative_path)` across every active file adds large write
-- amplification and blocks PostgreSQL HOT updates on `filesystem_entries`.
DROP INDEX IF EXISTS idx_filesystem_entries_scan_fingerprint_stat_lookup;

-- Consolidate the two overlapping `person_credits` lookup indexes:
--   old `idx_person_credits_person_item`   (person_type, provider, person_id, item_id)
--   old `idx_person_credits_person_lookup` (person_type, person_id, item_id)
-- A single covering index on `(person_type, person_id, provider, item_id)` satisfies both
-- `(person_type, person_id)` prefix lookups and `(person_type, provider, person_id)` equality
-- joins as index-only scans while eliminating one multi-hundred-MB B-tree.
DROP INDEX IF EXISTS idx_person_credits_person_lookup;
DROP INDEX IF EXISTS idx_person_credits_person_item;
CREATE INDEX idx_person_credits_person_item
    ON person_credits(person_type, person_id, provider, item_id);
