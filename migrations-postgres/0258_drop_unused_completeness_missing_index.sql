-- Drop the unused partial index on `item_metadata_completeness`: its only reader
-- (`list_confirmed_missing_metadata`) is unused in production builds, while the index
-- duplicates hundreds of thousands of missing-capability rows on every library scan.
DROP INDEX IF EXISTS idx_item_metadata_completeness_missing;
