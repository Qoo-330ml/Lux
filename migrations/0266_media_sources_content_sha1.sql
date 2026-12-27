ALTER TABLE media_sources ADD COLUMN content_sha1 TEXT;

CREATE INDEX IF NOT EXISTS idx_media_sources_content_sha1
    ON media_sources(content_sha1)
    WHERE content_sha1 IS NOT NULL;
