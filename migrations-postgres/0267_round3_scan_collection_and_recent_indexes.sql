-- Round 3 indexes for symlink scan updates, global collection work lookups,
-- and per-library recent read-model ordering.

-- 1. Partial index for symlink origin updates keyed by `(device, inode)` on FILE entries.
CREATE INDEX IF NOT EXISTS idx_filesystem_entries_device_inode
    ON filesystem_entries(device, inode)
    WHERE entry_kind = 'FILE' AND device IS NOT NULL AND inode IS NOT NULL;

-- 2. Lookup index for global collection sync batch-loading work sources by movie provider key.
CREATE INDEX IF NOT EXISTS idx_collection_item_references_movie
    ON collection_item_references(movie_provider, movie_provider_id, item_id);

-- 3. Include `sort_title` in `idx_catalog_items_latest_added` so
--    `ORDER BY latest_added_at DESC, sort_title, item_id` avoids a temp B-tree sort.
DROP INDEX IF EXISTS idx_catalog_items_latest_added;
CREATE INDEX idx_catalog_items_latest_added
    ON catalog_items(library_id, latest_added_at DESC, sort_title, item_id);

-- Note: `idx_media_items_merged_into` is already a partial index
-- (`WHERE merged_into_item_id IS NOT NULL`) on PostgreSQL since migration
-- `0182_partial_merged_into_index.sql`.
