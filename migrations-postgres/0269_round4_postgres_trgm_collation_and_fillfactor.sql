-- PostgreSQL-only Round 4 optimizations:
-- 1. Trigram GIN index for `person_credit_actors.person_name` substring search.
-- 2. HOT fillfactor on `web_playback_sessions` (frequently updated by heartbeats).
-- 3. `COLLATE "C"` B-tree index on `filesystem_entries(library_root_id, relative_path)` so
--    byte-order directory range queries (`>= 'dir/' AND < 'dir0'`) use the index regardless of
--    database locale.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE INDEX IF NOT EXISTS idx_person_credit_actors_name_trgm
    ON person_credit_actors USING gin (person_name gin_trgm_ops);

ALTER TABLE IF EXISTS web_playback_sessions SET (
    fillfactor = 75
);

CREATE INDEX IF NOT EXISTS idx_filesystem_entries_root_path_c
    ON filesystem_entries (library_root_id, relative_path COLLATE "C");
