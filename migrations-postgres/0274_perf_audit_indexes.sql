-- Performance audit indexes (S-2, S-3, S-9).

-- S-2: Partial index for STRM path suffix lookups via `fe.relative_path IN (?, ...)`.
CREATE INDEX IF NOT EXISTS idx_filesystem_entries_active_relative_path
    ON filesystem_entries(relative_path, library_root_id)
    WHERE is_missing = 0 AND entry_kind = 'FILE';

-- S-3: Covering index for item-type-agnostic provider ID lookups (`AnyProviderIdEquals`).
CREATE INDEX IF NOT EXISTS idx_media_item_provider_ids_provider_lookup
    ON media_item_provider_ids(provider, provider_id, media_item_id);

-- S-9: Partial covering index for upcoming episode range scans ordered by ISO premiere date.
CREATE INDEX IF NOT EXISTS idx_media_items_episode_premiere
    ON media_items(library_id, premiere_date, season_number, episode_number, id)
    WHERE item_type = 'EPISODE'
      AND removed_at IS NULL
      AND merged_into_item_id IS NULL
      AND premiere_date IS NOT NULL;
