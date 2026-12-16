-- ADR-055 Phase 2: plugin-scoped KV storage and explicit Host API permission grants.
ALTER TABLE installed_plugins
    ADD COLUMN granted_host_api_json TEXT NOT NULL DEFAULT '[]';

CREATE TABLE plugin_kv (
    plugin_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value_json TEXT NOT NULL,
    value_bytes INTEGER NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (plugin_id, key)
);

CREATE INDEX idx_plugin_kv_plugin_id ON plugin_kv (plugin_id);
