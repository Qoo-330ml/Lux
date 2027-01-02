CREATE TABLE playlists (
    id TEXT PRIMARY KEY NOT NULL,
    owner_user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    sort_name TEXT NOT NULL,
    overview TEXT,
    media_type TEXT NOT NULL DEFAULT 'Video' CHECK (media_type IN ('Video', 'Audio', 'Unknown')),
    is_public INTEGER NOT NULL DEFAULT 0 CHECK (is_public IN (0, 1)),
    created_at BIGINT NOT NULL DEFAULT (EXTRACT(EPOCH FROM NOW())::BIGINT),
    updated_at BIGINT NOT NULL DEFAULT (EXTRACT(EPOCH FROM NOW())::BIGINT)
);

CREATE INDEX idx_playlists_owner_updated
    ON playlists(owner_user_id, updated_at DESC, id ASC);

CREATE INDEX idx_playlists_public_sort
    ON playlists(is_public, sort_name, id);

CREATE TABLE playlist_items (
    id TEXT PRIMARY KEY NOT NULL,
    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    media_item_id TEXT NOT NULL REFERENCES media_items(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    added_at BIGINT NOT NULL DEFAULT (EXTRACT(EPOCH FROM NOW())::BIGINT)
);

CREATE INDEX idx_playlist_items_playlist_pos
    ON playlist_items(playlist_id, position ASC, id ASC);

CREATE INDEX idx_playlist_items_media_item
    ON playlist_items(media_item_id);
