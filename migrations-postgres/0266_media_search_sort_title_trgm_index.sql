-- PostgreSQL search evaluates `title ILIKE ? OR original_title ILIKE ? OR sort_title ILIKE ?
-- OR aliases ILIKE ?` (`search_catalog_item_ids_postgres`). Migration 0214 created trigram GIN
-- indexes for `title`, `original_title`, and `aliases`, leaving `sort_title` unindexed and
-- forcing a sequential scan of `media_search` instead of a 4-branch `BitmapOr`.
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE INDEX IF NOT EXISTS idx_media_search_sort_title_trgm
    ON media_search USING gin (sort_title gin_trgm_ops);
