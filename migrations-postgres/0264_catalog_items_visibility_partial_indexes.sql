-- Partial indexes for `catalog_items` visibility counts and container child-existence probes.
--
-- 1. Narrow covering partial index for available, non-removed, non-merged items so library/recent
--    availability counts can run as index-only scans instead of scanning full heap pages.
CREATE INDEX IF NOT EXISTS idx_catalog_items_available_type
    ON catalog_items(library_id, item_type)
    WHERE removed_at IS NULL
      AND merged_into IS NULL
      AND has_available_source = 1;

-- 2. Partial parent/series child-lookup indexes so split `EXISTS` visibility checks for
--    source-less containers (`SERIES`/`SEASON`/`BOX_SET`/`FOLDER`) resolve via direct index-only
--    probes instead of `BitmapOr` + heap rechecks.
CREATE INDEX IF NOT EXISTS idx_catalog_items_visible_parent
    ON catalog_items(parent_id)
    WHERE removed_at IS NULL
      AND merged_into IS NULL
      AND has_available_source = 1
      AND parent_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_catalog_items_visible_series
    ON catalog_items(series_id)
    WHERE removed_at IS NULL
      AND merged_into IS NULL
      AND has_available_source = 1
      AND series_id IS NOT NULL;
