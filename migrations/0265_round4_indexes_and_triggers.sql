-- Round 4 indexes and triggers (DB-3, DB-7, DB-9, DB-10, SCAN-8).

-- ============================================================================
-- 1. DB-3: Partial read-model sort indexes on `catalog_items` and drop unused
--    full-table parent/series indexes superseded by `idx_catalog_items_visible_*`.
-- ============================================================================
DROP INDEX IF EXISTS idx_catalog_items_parent;
DROP INDEX IF EXISTS idx_catalog_items_series;

DROP INDEX IF EXISTS idx_catalog_items_latest_added;
CREATE INDEX idx_catalog_items_latest_added
    ON catalog_items(library_id, latest_added_at DESC, sort_title, item_id)
    WHERE removed_at IS NULL
      AND merged_into IS NULL
      AND item_type IN ('MOVIE', 'SERIES');

DROP INDEX IF EXISTS idx_catalog_items_recent_sort_added;
CREATE INDEX idx_catalog_items_recent_sort_added
    ON catalog_items(
        library_id, recent_added_at DESC, sort_title, item_id, item_type, has_available_source
    )
    WHERE removed_at IS NULL AND merged_into IS NULL;

DROP INDEX IF EXISTS idx_catalog_items_recent_sort;
CREATE INDEX idx_catalog_items_recent_sort
    ON catalog_items(
        library_id, effective_added_at DESC, sort_title, item_id, item_type, has_available_source
    )
    WHERE removed_at IS NULL AND merged_into IS NULL;

DROP INDEX IF EXISTS idx_catalog_items_sort;
CREATE INDEX idx_catalog_items_sort
    ON catalog_items(library_id, sort_title, item_id, item_type, has_available_source)
    WHERE removed_at IS NULL AND merged_into IS NULL;

CREATE INDEX IF NOT EXISTS idx_catalog_items_rating_sort
    ON catalog_items(
        library_id,
        (CASE WHEN rating IS NULL THEN 1 ELSE 0 END) ASC,
        rating DESC,
        sort_title ASC,
        item_id ASC
    )
    WHERE removed_at IS NULL
      AND merged_into IS NULL
      AND item_type IN ('MOVIE', 'SERIES', 'VIDEO', 'BOX_SET');

CREATE INDEX IF NOT EXISTS idx_catalog_items_production_year_sort
    ON catalog_items(
        library_id,
        (CASE WHEN production_year IS NULL THEN 1 ELSE 0 END) ASC,
        production_year DESC,
        sort_title ASC,
        item_id ASC
    )
    WHERE removed_at IS NULL
      AND merged_into IS NULL
      AND item_type IN ('MOVIE', 'SERIES', 'VIDEO', 'BOX_SET');

-- ============================================================================
-- 2. DB-7: Drop verified redundant PK/UNIQUE duplicate and dead indexes.
-- ============================================================================
-- Exact duplicate of PK(item_id, provider, provider_id, capability).
DROP INDEX IF EXISTS idx_metadata_capability_attempts_item;
-- Left prefix of UNIQUE(manifest_id, library_root_id, relative_path) and
-- idx_scan_manifest_deltas_parent_key.
DROP INDEX IF EXISTS idx_scan_manifest_deltas_manifest_root_id;
-- Left prefix of UNIQUE(item_id, alias_normalized).
DROP INDEX IF EXISTS idx_item_aliases_item_id;
-- Dead sort index: DateCreated orders by per-series episode rollup, never plain added_at.
DROP INDEX IF EXISTS idx_media_items_library_added_sort;
-- Exact duplicate of UNIQUE(source_base_url, emby_user_id).
DROP INDEX IF EXISTS idx_emby_migration_user_bindings_source;
-- Exact duplicate of UNIQUE(root_id).
DROP INDEX IF EXISTS idx_library_root_history_root_id;
-- Left prefix of UNIQUE(library_id, canonical_path).
DROP INDEX IF EXISTS idx_library_roots_library_id;
-- Exact duplicate of UNIQUE(library_id, position).
DROP INDEX IF EXISTS idx_library_scrapers_position;
-- Left prefix of PK(plugin_id, key).
DROP INDEX IF EXISTS idx_plugin_kv_plugin_id;
-- Left prefix of PK(owner_type, owner_id, task_type).
DROP INDEX IF EXISTS idx_scheduled_task_configs_owner;
-- Exact duplicate of UNIQUE(user_id, position).
DROP INDEX IF EXISTS idx_user_library_order_position;

-- ============================================================================
-- 3. DB-9: Compact indexes for playback sessions, metadata candidate compaction,
--    hourly user/session cleanup, FK cascades, and played-state lookups.
-- ============================================================================
CREATE INDEX IF NOT EXISTS idx_web_playback_sessions_user_heartbeat
    ON web_playback_sessions(user_id, last_heartbeat_at DESC);

CREATE INDEX IF NOT EXISTS idx_web_playback_sessions_active_play_session
    ON web_playback_sessions(play_session_id)
    WHERE state = 'ACTIVE';

CREATE INDEX IF NOT EXISTS idx_metadata_candidates_selected_uncompacted
    ON metadata_candidates(updated_at, id)
    WHERE status = 'SELECTED' AND candidate_json <> '{}';

CREATE INDEX IF NOT EXISTS idx_user_invitations_terminal_expiry
    ON user_invitations(expires_at, id)
    WHERE status <> 'PENDING';

CREATE INDEX IF NOT EXISTS idx_mail_outbox_terminal_updated
    ON mail_outbox(updated_at, id)
    WHERE status IN ('SENT', 'FAILED');

CREATE INDEX IF NOT EXISTS idx_user_devices_last_seen
    ON user_devices(last_seen_at, user_id, device_id);

CREATE INDEX IF NOT EXISTS idx_media_merge_records_undone
    ON media_merge_records(undone_at, id)
    WHERE undone_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_media_merge_records_library_id
    ON media_merge_records(library_id);

CREATE INDEX IF NOT EXISTS idx_user_registration_requests_terminal_expiry
    ON user_registration_requests(expires_at, id)
    WHERE status IN ('APPROVED', 'REJECTED', 'EXPIRED');

CREATE INDEX IF NOT EXISTS idx_web_sessions_expires_at
    ON web_sessions(expires_at, id);

CREATE INDEX IF NOT EXISTS idx_web_sessions_revoked_at
    ON web_sessions(revoked_at, id)
    WHERE revoked_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_access_tokens_revoked_at
    ON access_tokens(revoked_at, id)
    WHERE revoked_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_access_tokens_playback_expires_at
    ON access_tokens(expires_at, id)
    WHERE scope = 'PLAYBACK' AND expires_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_playback_sessions_stopped_cleanup
    ON playback_sessions(last_event_at, id)
    WHERE state = 'STOPPED';

CREATE INDEX IF NOT EXISTS idx_playback_admissions_released_cleanup
    ON playback_admissions(last_seen_at, user_id, play_session_id)
    WHERE state = 'RELEASED';

CREATE INDEX IF NOT EXISTS idx_merge_suppressions_library_id
    ON merge_suppressions(library_id);

CREATE INDEX IF NOT EXISTS idx_playback_history_event_archive_user_id
    ON playback_history_event_archive(user_id);

CREATE INDEX IF NOT EXISTS idx_user_access_blacklist_rules_created_by
    ON user_access_blacklist_rules(created_by)
    WHERE created_by IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_user_item_state_played
    ON user_item_state(user_id, item_id)
    WHERE is_played = 1;

-- ============================================================================
-- 4. SCAN-8: Partial title/year identity-merge index on active top-level items.
-- ============================================================================
CREATE INDEX IF NOT EXISTS idx_media_items_identity_merge_title
    ON media_items(library_id, item_type, sort_title, production_year)
    WHERE removed_at IS NULL
      AND merged_into_item_id IS NULL
      AND item_type IN ('MOVIE', 'SERIES');

-- ============================================================================
-- 5. DB-10: Guard SQLite provider-ID triggers against unchanged/empty JSON and
--    restrict content-restriction queue insertion to classifiable media types.
-- ============================================================================
DROP TRIGGER IF EXISTS media_item_provider_ids_ai;
CREATE TRIGGER media_item_provider_ids_ai
AFTER INSERT ON media_items
WHEN NEW.provider_ids_json IS NOT NULL
  AND NEW.provider_ids_json <> ''
  AND NEW.provider_ids_json <> '{}'
BEGIN
    INSERT OR IGNORE INTO media_item_provider_ids
        (media_item_id, item_type, provider, provider_id)
    SELECT NEW.id, NEW.item_type, lower(json_each.key), json_each.value
    FROM (
        SELECT NEW.provider_ids_json AS raw_json
        WHERE json_valid(NEW.provider_ids_json)
    ) AS valid_providers
    JOIN json_each(valid_providers.raw_json) AS json_each
    WHERE json_each.type = 'text';
END;

DROP TRIGGER IF EXISTS media_item_provider_ids_au;
CREATE TRIGGER media_item_provider_ids_au
AFTER UPDATE OF item_type, provider_ids_json ON media_items
WHEN OLD.item_type IS NOT NEW.item_type
  OR OLD.provider_ids_json IS NOT NEW.provider_ids_json
BEGIN
    DELETE FROM media_item_provider_ids WHERE media_item_id = NEW.id;
    INSERT OR IGNORE INTO media_item_provider_ids
        (media_item_id, item_type, provider, provider_id)
    SELECT NEW.id, NEW.item_type, lower(json_each.key), json_each.value
    FROM (
        SELECT NEW.provider_ids_json AS raw_json
        WHERE NEW.provider_ids_json IS NOT NULL
          AND NEW.provider_ids_json <> ''
          AND NEW.provider_ids_json <> '{}'
          AND json_valid(NEW.provider_ids_json)
    ) AS valid_providers
    JOIN json_each(valid_providers.raw_json) AS json_each
    WHERE json_each.type = 'text';
END;

DROP TRIGGER IF EXISTS trg_media_items_content_restriction_index_queue_insert;
CREATE TRIGGER trg_media_items_content_restriction_index_queue_insert
AFTER INSERT ON media_items
WHEN NEW.item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE', 'VIDEO')
BEGIN
    INSERT INTO media_content_restriction_index_queue (item_id)
    VALUES (NEW.id)
    ON CONFLICT(item_id) DO UPDATE SET queued_at = unixepoch();
END;
