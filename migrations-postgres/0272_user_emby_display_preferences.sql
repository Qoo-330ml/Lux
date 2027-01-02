CREATE TABLE user_emby_display_preferences (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    client TEXT NOT NULL,
    display_preferences_id TEXT NOT NULL,
    preferences_json TEXT NOT NULL,
    updated_at BIGINT NOT NULL DEFAULT (EXTRACT(EPOCH FROM NOW())::BIGINT),
    PRIMARY KEY (user_id, client, display_preferences_id)
);

CREATE INDEX idx_user_emby_display_preferences_user_updated
    ON user_emby_display_preferences(user_id, updated_at);
