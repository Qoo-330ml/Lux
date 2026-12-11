-- Phase 3 redundant and zero-scan index consolidation (PostgreSQL).
--
-- 1. `idx_metadata_image_attempts_item (item_id, image_type)` is an exact leftmost
--    prefix of `PRIMARY KEY (item_id, image_type, candidate_key)`.
-- 2. `idx_item_images_source_url` had ~86% NULL `source_url` rows in production;
--    restricting it to `WHERE source_url IS NOT NULL` matches the only lookup
--    (`list_existing_item_image_source_urls`) while shrinking it ~7x.
-- 3. Merge the duplicate `item_images_item_id_image_type_image_index_key` unique
--    constraint and `idx_item_images_recommendation_lookup (item_id, image_type,
--    image_index, id)` into a single covering unique index using `INCLUDE (id)`,
--    satisfying both `ON CONFLICT (item_id, image_type, image_index)` and index-only
--    recommendation lookups.
-- 4. `idx_chapter_detection_source_states_retry`, `idx_danmaku_tracks_status`, and
--    `idx_danmaku_tracks_provider_episode` have zero production query predicates.
-- 5. Consolidate `idx_person_credits_lux_person (person_type, lux_person_id)` and
--    `idx_person_credits_lux_person_id (lux_person_id)` into one composite index
--    `(lux_person_id, person_type)` serving both single-column merge/count lookups
--    and `(person_type, lux_person_id)` equality lookups.

DROP INDEX IF EXISTS idx_metadata_image_attempts_item;

DROP INDEX IF EXISTS idx_item_images_source_url;
CREATE INDEX idx_item_images_source_url
    ON item_images(item_id, image_type, source_url)
    WHERE source_url IS NOT NULL;

ALTER TABLE item_images
    DROP CONSTRAINT IF EXISTS item_images_item_id_image_type_image_index_key;
DROP INDEX IF EXISTS idx_item_images_recommendation_lookup;
CREATE UNIQUE INDEX idx_item_images_recommendation_lookup
    ON item_images(item_id, image_type, image_index)
    INCLUDE (id);

DROP INDEX IF EXISTS idx_chapter_detection_source_states_retry;
DROP INDEX IF EXISTS idx_danmaku_tracks_status;
DROP INDEX IF EXISTS idx_danmaku_tracks_provider_episode;

DROP INDEX IF EXISTS idx_person_credits_lux_person;
DROP INDEX IF EXISTS idx_person_credits_lux_person_id;
CREATE INDEX idx_person_credits_lux_person_id
    ON person_credits(lux_person_id, person_type);
