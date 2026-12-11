-- Keep media_streams and item_images HOT-friendly and ensure autovacuum/autoanalyze run
-- promptly on large tables so pg_stat_user_tables row counts stay trustworthy for maintenance.

ALTER TABLE IF EXISTS media_streams SET (
    fillfactor = 85,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 2000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 2000
);

ALTER TABLE IF EXISTS item_images SET (
    fillfactor = 85,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 1000,
    autovacuum_analyze_scale_factor = 0.02,
    autovacuum_analyze_threshold = 1000
);
