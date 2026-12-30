ALTER TABLE users ADD COLUMN disabled_reason TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN disabled_message TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN disabled_at INTEGER;

CREATE INDEX IF NOT EXISTS idx_users_disabled_reason
    ON users(disabled_reason)
    WHERE is_disabled = 1;
