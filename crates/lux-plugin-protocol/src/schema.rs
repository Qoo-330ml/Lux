//! Canonical JSON Schema (Draft 2020-12) definitions for Lux plugin manifests and stdio RPC
//! envelopes.
//!
//! External plugin authors using Python, TypeScript, Go, or Rust can export these schemas with
//! `lux-plugin schema` for IDE autocompletion and CI validation.

use serde_json::{Value, json};

use crate::{
    ALL_HOST_API_PERMISSIONS, ALL_LUX_EDITIONS, ALL_PLUGIN_UI_MOUNT_PLACEMENTS,
    ALL_SUBSCRIBABLE_EVENTS, EVENT_DISPATCH_METHOD, EVENTS_SUBSCRIBE_CAPABILITY,
    HOST_ITEM_GET_METHOD, HOST_ITEM_LIST_METHOD, HOST_ITEM_UPSERT_CHAPTERS_METHOD,
    HOST_ITEM_UPSERT_RATINGS_METHOD, HOST_KV_DELETE_METHOD, HOST_KV_GET_METHOD,
    HOST_KV_LIST_METHOD, HOST_KV_SET_METHOD, HOST_LIBRARY_LIST_METHOD, HOST_METADATA_SEARCH_METHOD,
    HOST_NOTIFICATIONS_SEND_METHOD, HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD,
    HOST_P115_CLEAN_RECYCLE_BIN_METHOD, HOST_P115_CREATE_DIR_METHOD, HOST_P115_DELETE_FILES_METHOD,
    HOST_P115_GET_ACCOUNT_PROFILE_METHOD, HOST_P115_LIST_ACCOUNTS_METHOD,
    HOST_P115_LIST_DIR_ENTRIES_METHOD, HOST_P115_LIST_DIR_FILES_METHOD,
    HOST_P115_LIST_DIR_RECURSIVE_METHOD, HOST_P115_LIST_SHARE_RECURSIVE_METHOD,
    HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD, HOST_P115_SHARE_RECEIVE_METHOD,
    HOST_P115_SHARE_SEND_METHOD, HOST_PLAYBACK_MARK_PLAYED_METHOD,
    HOST_PLAYBACK_UPDATE_PROGRESS_METHOD, HOST_PLAYBACK_USER_STATE_METHOD,
    HOST_RUNTIME_PUBLIC_BASE_URL_METHOD, HOST_SIDECAR_WRITE_DANMAKU_METHOD,
    HOST_SIDECAR_WRITE_SUBTITLE_METHOD, HOST_STRM_DELETE_METHOD, HOST_STRM_TRIGGER_SCAN_METHOD,
    HOST_STRM_UPSERT_METHOD, HOST_TASK_REPORT_PROGRESS_METHOD, HOST_USERS_CREATE_METHOD,
    HOST_USERS_GET_METHOD, HOST_USERS_LIST_METHOD, HOST_USERS_RESOLVE_BY_USERNAME_METHOD,
    HOST_USERS_SET_BAN_STATE_METHOD, HOST_USERS_SET_EXPIRATION_METHOD, HOST_USERS_SET_GROUP_METHOD,
    HTTP_PUBLIC_WEBHOOK_CAPABILITY, MEDIA_SOURCE_KIND_LOCAL_FILE, MEDIA_SOURCE_KIND_STRM_URL,
    PLUGIN_API_VERSION, PLUGIN_API_VERSION_V2, PLUGIN_API_VERSION_V3, PLUGIN_CATEGORY_AUTOMATION,
    PLUGIN_CATEGORY_DOWNLOADER, PLUGIN_CATEGORY_INTEGRATION, PLUGIN_CATEGORY_MEDIA,
    PLUGIN_CATEGORY_MIGRATION, PLUGIN_CATEGORY_NETWORK, PLUGIN_CATEGORY_NOTIFICATION,
    PLUGIN_CATEGORY_SCRAPER, PLUGIN_CATEGORY_SOURCE, PLUGIN_CATEGORY_STORAGE,
    PLUGIN_CATEGORY_UTILITY, PLUGIN_CONFIG_CHANGED_METHOD, PLUGIN_FORMAT_VERSION,
    PLUGIN_FORMAT_VERSION_V2, PLUGIN_HEALTH_METHOD, PLUGIN_HELLO_METHOD, PLUGIN_SHUTDOWN_METHOD,
    PLUGIN_TRANSPORT_STDIO_JSONRPC, PLUGIN_TRANSPORT_UDS_HTTP, PLUGIN_TYPE_CHAPTER_DETECTOR,
    PLUGIN_TYPE_DANMAKU, PLUGIN_TYPE_DATA_MIGRATION, PLUGIN_TYPE_GENERAL, PLUGIN_TYPE_IP_LOCATION,
    PLUGIN_TYPE_LOGIN_BACKGROUND, PLUGIN_TYPE_MEDIA_PROBE, PLUGIN_TYPE_METADATA,
    PLUGIN_TYPE_NOTIFICATION, PLUGIN_TYPE_STRM_RESOLVER, PLUGIN_TYPE_SUBTITLE,
    PLUGIN_TYPE_VFS_DOWNLOADER, PLUGIN_TYPE_VFS_SOURCE, PLUGIN_TYPE_VFS_STORAGE,
    QUOTA_BALANCE_METHOD, QUOTA_CHARGE_HOOK_CAPABILITY, QUOTA_COMMIT_METHOD, QUOTA_REFUND_METHOD,
    QUOTA_RESERVE_METHOD, SUBTITLE_DOWNLOAD_METHOD, SUBTITLE_SEARCH_METHOD, TASK_CANCEL_METHOD,
    TASK_RUN_METHOD, TASKS_RUN_CAPABILITY, UI_PANEL_CAPABILITY,
};

pub const MANIFEST_SCHEMA_FILENAME: &str = "plugin-manifest.v1.schema.json";
pub const RPC_SCHEMA_FILENAME: &str = "plugin-rpc.v1.schema.json";
pub const MANIFEST_V2_SCHEMA_FILENAME: &str = "plugin-manifest.v2.schema.json";
pub const RPC_V2_SCHEMA_FILENAME: &str = "plugin-rpc.v2.schema.json";

/// Returns the Draft 2020-12 JSON Schema for a Lux v1 `manifest.json`.
pub fn manifest_v1_schema() -> Value {
    let runtime = runtime_schema();
    let emby_routes = emby_routes_schema();
    let config_fields = config_fields_schema();
    let scheduled_tasks = scheduled_tasks_schema();
    let permissions = permissions_schema();
    let files = files_schema();
    let signature = signature_schema();

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://lux.dev/schemas/plugin-manifest.v1.schema.json",
        "title": "Lux Plugin Manifest (v1)",
        "description": "Manifest contract validated by Lux host runtime and lux-plugin CLI.",
        "type": "object",
        "additionalProperties": false,
        "required": [
            "formatVersion",
            "id",
            "name",
            "version",
            "apiVersion",
            "runtime",
            "type"
        ],
        "properties": {
            "formatVersion": { "type": "integer", "const": PLUGIN_FORMAT_VERSION },
            "id": {
                "type": "string",
                "minLength": 1,
                "maxLength": 128,
                "description": "Reverse-domain unique plugin identifier, e.g. org.example.my-plugin."
            },
            "name": { "type": "string", "minLength": 1, "maxLength": 256 },
            "description": { "type": ["string", "null"] },
            "icon": {
                "type": ["string", "null"],
                "minLength": 1,
                "maxLength": 256,
                "description": "Optional relative path to a plugin icon image inside the package (.svg, .png, .webp, .jpg, .jpeg, .ico)."
            },
            "version": {
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "description": "SemVer version string, e.g. 0.1.0."
            },
            "apiVersion": {
                "type": "integer",
                "const": PLUGIN_API_VERSION,
                "description": "Integer protocol version (must be numeric 1, not string \"1\")."
            },
            "runtime": runtime,
            "type": {
                "type": "string",
                "enum": [
                    PLUGIN_TYPE_METADATA,
                    PLUGIN_TYPE_MEDIA_PROBE,
                    PLUGIN_TYPE_IP_LOCATION,
                    PLUGIN_TYPE_STRM_RESOLVER,
                    PLUGIN_TYPE_CHAPTER_DETECTOR,
                    PLUGIN_TYPE_NOTIFICATION,
                    PLUGIN_TYPE_DATA_MIGRATION,
                    PLUGIN_TYPE_DANMAKU,
                    PLUGIN_TYPE_SUBTITLE,
                    PLUGIN_TYPE_LOGIN_BACKGROUND
                ]
            },
            "category": {
                "type": "string",
                "enum": [
                    PLUGIN_CATEGORY_SCRAPER,
                    PLUGIN_CATEGORY_MEDIA,
                    PLUGIN_CATEGORY_NETWORK,
                    PLUGIN_CATEGORY_NOTIFICATION,
                    PLUGIN_CATEGORY_MIGRATION,
                    PLUGIN_CATEGORY_UTILITY
                ]
            },
            "providerKey": { "type": ["string", "null"], "maxLength": 64 },
            "aliases": {
                "type": "array",
                "default": [],
                "items": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "supportedItemTypes": {
                "type": "array",
                "default": [],
                "items": { "type": "string", "minLength": 1 }
            },
            "supportedMediaSourceKinds": {
                "type": "array",
                "default": [],
                "items": {
                    "type": "string",
                    "enum": [MEDIA_SOURCE_KIND_LOCAL_FILE, MEDIA_SOURCE_KIND_STRM_URL]
                }
            },
            "compatibleEditions": compatible_editions_schema(),
            "capabilities": {
                "type": "array",
                "default": [],
                "items": { "type": "string", "minLength": 1 }
            },
            "embyRoutes": emby_routes,
            "configFields": config_fields,
            "scheduledTasks": scheduled_tasks,
            "permissions": permissions,
            "files": files,
            "signature": signature
        }
    })
}

fn compatible_editions_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "maxItems": 8,
        "uniqueItems": true,
        "description": "Optional Lux editions this plugin is compatible with. Omitted or empty means universal compatibility.",
        "items": {
            "type": "string",
            "enum": ALL_LUX_EDITIONS
        }
    })
}

fn runtime_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "entrypoint"],
        "properties": {
            "kind": { "type": "string", "enum": ["process", "builtin"] },
            "entrypoint": {
                "type": "string",
                "minLength": 1,
                "description": "Relative path to the executable inside the plugin package."
            },
            "transport": {
                "type": ["string", "null"],
                "enum": [PLUGIN_TRANSPORT_STDIO_JSONRPC, PLUGIN_TRANSPORT_UDS_HTTP, null],
                "description": "Wire transport protocol for process plugins ('stdio-jsonrpc' or 'uds-http')."
            }
        }
    })
}

fn emby_routes_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["method", "path", "rpcMethod"],
            "properties": {
                "method": {
                    "type": "string",
                    "enum": ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"]
                },
                "path": { "type": "string", "minLength": 1, "maxLength": 256 },
                "rpcMethod": { "type": "string", "minLength": 1 }
            }
        }
    })
}

fn config_fields_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["key", "label", "type"],
            "properties": {
                "key": { "type": "string", "minLength": 1 },
                "label": { "type": "string", "minLength": 1 },
                "type": {
                    "type": "string",
                    "enum": ["text", "textarea", "password", "select", "toggle", "number", "image"]
                },
                "required": { "type": "boolean", "default": false },
                "sensitive": { "type": "boolean", "default": false },
                "description": { "type": ["string", "null"] },
                "multiple": { "type": "boolean", "default": false },
                "options": {
                    "type": "array",
                    "default": [],
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["value", "label"],
                        "properties": {
                            "value": { "type": "string" },
                            "label": { "type": "string" }
                        }
                    }
                },
                "optionsSource": { "type": ["string", "null"] },
                "defaultValue": {},
                "minimum": { "type": ["integer", "null"] },
                "maximum": { "type": ["integer", "null"] }
            }
        }
    })
}

fn scheduled_tasks_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": [
                "taskType",
                "ownerType",
                "name",
                "description",
                "scheduleConfigKey",
                "defaultSchedule"
            ],
            "properties": {
                "taskType": { "type": "string", "minLength": 1, "maxLength": 128 },
                "ownerType": { "type": "string", "enum": ["GLOBAL", "LIBRARY"] },
                "name": { "type": "string", "minLength": 1, "maxLength": 256 },
                "description": { "type": "string", "minLength": 1, "maxLength": 1024 },
                "scheduleConfigKey": { "type": "string", "minLength": 1 },
                "defaultSchedule": { "type": "string", "minLength": 9, "maxLength": 128 },
                "requiredConfigKeys": {
                    "type": "array",
                    "default": [],
                    "items": { "type": "string" }
                },
                "ownerConfigKey": { "type": ["string", "null"] },
                "resourceLimit": { "type": "object", "default": {} }
            }
        }
    })
}

fn permissions_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "network": {
                "type": "array",
                "default": [],
                "maxItems": 32,
                "items": { "type": "string", "maxLength": 255 }
            },
            "imageHosts": {
                "type": "array",
                "default": [],
                "maxItems": 32,
                "items": { "type": "string", "maxLength": 253 }
            },
            "filesystem": {
                "type": "array",
                "default": [],
                "maxItems": 16,
                "items": { "type": "string", "maxLength": 64 }
            }
        }
    })
}

fn files_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["path", "sha256"],
            "properties": {
                "path": { "type": "string", "minLength": 1 },
                "sha256": { "type": "string", "pattern": "^[0-9a-fA-F]{64}$" }
            }
        }
    })
}

fn signature_schema() -> Value {
    json!({
        "type": ["object", "null"],
        "additionalProperties": false,
        "required": ["algorithm", "keyId", "value"],
        "properties": {
            "algorithm": { "type": "string", "const": "ed25519" },
            "keyId": { "type": "string", "minLength": 1, "maxLength": 128 },
            "value": { "type": "string", "minLength": 1, "maxLength": 4096 }
        }
    })
}

/// Returns the Draft 2020-12 JSON Schema for Lux v1 newline-delimited JSON RPC frames and
/// lifecycle payloads.
pub fn rpc_v1_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://lux.dev/schemas/plugin-rpc.v1.schema.json",
        "title": "Lux Plugin Stdio RPC Protocol (v1)",
        "description": "Line-delimited JSON request/response envelope exchanged over stdin/stdout (max 4 MiB per response line; logs must go to stderr).",
        "$defs": {
            "request": {
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "method", "params"],
                "properties": {
                    "id": { "type": "string", "minLength": 1 },
                    "method": { "type": "string", "minLength": 1 },
                    "params": {}
                }
            },
            "rpcError": {
                "type": "object",
                "additionalProperties": false,
                "required": ["code", "message"],
                "properties": {
                    "code": { "type": "string", "minLength": 1 },
                    "message": { "type": "string" }
                }
            },
            "response": {
                "type": "object",
                "additionalProperties": false,
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "minLength": 1 },
                    "result": {},
                    "error": { "$ref": "#/$defs/rpcError" }
                },
                "oneOf": [
                    { "required": ["result"] },
                    { "required": ["error"] }
                ]
            },
            "lifecycleMethods": {
                "description": "Standard optional v1 lifecycle methods probed/invoked by the host.",
                "enum": [
                    PLUGIN_HELLO_METHOD,
                    PLUGIN_HEALTH_METHOD,
                    PLUGIN_SHUTDOWN_METHOD
                ]
            },
            "helloResult": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "version": { "type": "string" },
                    "apiVersion": { "type": "integer", "minimum": 1 },
                    "capabilities": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                }
            },
            "healthResult": {
                "type": "object",
                "anyOf": [
                    { "required": ["status"] },
                    { "required": ["available"] }
                ],
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": ["ok", "degraded", "error"]
                    },
                    "available": { "type": "boolean" },
                    "configured": { "type": "boolean" },
                    "message": { "type": ["string", "null"] },
                    "details": {}
                }
            },
            "shutdownResult": {
                "type": "object",
                "properties": {
                    "ok": { "type": "boolean" },
                    "accepted": { "type": "boolean" }
                }
            }
        }
    })
}

/// Returns the Draft 2020-12 JSON Schema for a Lux v2 `manifest.json` (`apiVersion: 2`).
pub fn manifest_v2_schema() -> Value {
    let runtime = runtime_schema();
    let emby_routes = emby_routes_schema();
    let config_fields = config_fields_schema();
    let scheduled_tasks = v2_scheduled_tasks_schema();
    let permissions = v2_permissions_schema();
    let files = files_schema();
    let signature = signature_schema();

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://lux.dev/schemas/plugin-manifest.v2.schema.json",
        "title": "Lux Plugin Manifest (v2)",
        "description": "Manifest contract for Lux Platform v2 plugins supporting general type, event subscriptions, generic tasks, and declared Host APIs.",
        "type": "object",
        "additionalProperties": false,
        "required": [
            "formatVersion",
            "id",
            "name",
            "version",
            "apiVersion",
            "runtime",
            "type"
        ],
        "properties": {
            "formatVersion": {
                "type": "integer",
                "enum": [PLUGIN_FORMAT_VERSION, PLUGIN_FORMAT_VERSION_V2]
            },
            "id": { "type": "string", "minLength": 1, "maxLength": 128 },
            "name": { "type": "string", "minLength": 1, "maxLength": 256 },
            "description": { "type": ["string", "null"] },
            "icon": {
                "type": ["string", "null"],
                "minLength": 1,
                "maxLength": 256,
                "description": "Optional relative path to a plugin icon image inside the package (.svg, .png, .webp, .jpg, .jpeg, .ico)."
            },
            "version": { "type": "string", "minLength": 1, "maxLength": 64 },
            "apiVersion": {
                "type": "integer",
                "enum": [PLUGIN_API_VERSION_V2, PLUGIN_API_VERSION_V3],
                "description": "Integer protocol version (2 for bidirectional stdio JSON-RPC, 3 for uds-http)."
            },
            "runtime": runtime,
            "type": {
                "type": "string",
                "enum": [
                    PLUGIN_TYPE_GENERAL,
                    PLUGIN_TYPE_METADATA,
                    PLUGIN_TYPE_MEDIA_PROBE,
                    PLUGIN_TYPE_IP_LOCATION,
                    PLUGIN_TYPE_STRM_RESOLVER,
                    PLUGIN_TYPE_CHAPTER_DETECTOR,
                    PLUGIN_TYPE_NOTIFICATION,
                    PLUGIN_TYPE_DATA_MIGRATION,
                    PLUGIN_TYPE_DANMAKU,
                    PLUGIN_TYPE_SUBTITLE,
                    PLUGIN_TYPE_LOGIN_BACKGROUND,
                    PLUGIN_TYPE_VFS_STORAGE,
                    PLUGIN_TYPE_VFS_SOURCE,
                    PLUGIN_TYPE_VFS_DOWNLOADER
                ]
            },
            "category": {
                "type": "string",
                "enum": [
                    PLUGIN_CATEGORY_AUTOMATION,
                    PLUGIN_CATEGORY_INTEGRATION,
                    PLUGIN_CATEGORY_UTILITY,
                    PLUGIN_CATEGORY_MEDIA,
                    PLUGIN_CATEGORY_SCRAPER,
                    PLUGIN_CATEGORY_NETWORK,
                    PLUGIN_CATEGORY_NOTIFICATION,
                    PLUGIN_CATEGORY_MIGRATION,
                    PLUGIN_CATEGORY_STORAGE,
                    PLUGIN_CATEGORY_SOURCE,
                    PLUGIN_CATEGORY_DOWNLOADER
                ]
            },
            "providerKey": { "type": ["string", "null"], "maxLength": 64 },
            "aliases": {
                "type": "array",
                "default": [],
                "items": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "supportedItemTypes": {
                "type": "array",
                "default": [],
                "items": { "type": "string", "minLength": 1 }
            },
            "supportedMediaSourceKinds": {
                "type": "array",
                "default": [],
                "items": {
                    "type": "string",
                    "enum": [MEDIA_SOURCE_KIND_LOCAL_FILE, MEDIA_SOURCE_KIND_STRM_URL]
                }
            },
            "compatibleEditions": compatible_editions_schema(),
            "capabilities": {
                "type": "array",
                "default": [],
                "description": format!(
                    "Declared capabilities (e.g. {}, {}, {}, {}, {}, or domain slot capabilities).",
                    EVENTS_SUBSCRIBE_CAPABILITY,
                    TASKS_RUN_CAPABILITY,
                    UI_PANEL_CAPABILITY,
                    HTTP_PUBLIC_WEBHOOK_CAPABILITY,
                    QUOTA_CHARGE_HOOK_CAPABILITY
                ),
                "items": { "type": "string", "minLength": 1 }
            },
            "uiPanel": {
                "type": ["object", "null"],
                "additionalProperties": false,
                "description": "Optional admin workbench panel metadata for apiVersion >= 3 uds-http plugins declaring ui.panel.",
                "properties": {
                    "title": { "type": ["string", "null"], "minLength": 1, "maxLength": 128 },
                    "entryPath": { "type": ["string", "null"], "minLength": 1, "maxLength": 256 }
                }
            },
            "uiMounts": ui_mounts_schema(),
            "publicWebhooks": public_webhooks_schema(),
            "subscribedEvents": {
                "type": "array",
                "default": [],
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "enum": ALL_SUBSCRIBABLE_EVENTS
                }
            },
            "embyRoutes": emby_routes,
            "configFields": config_fields,
            "scheduledTasks": scheduled_tasks,
            "permissions": permissions,
            "files": files,
            "signature": signature
        }
    })
}

fn ui_mounts_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "maxItems": 16,
        "description": "Dynamic UI navigation and page mounts for apiVersion >= 3 uds-http plugins declaring ui.panel.",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "placement", "label", "entryPath"],
            "properties": {
                "id": { "type": "string", "minLength": 1, "maxLength": 64 },
                "placement": { "type": "string", "enum": ALL_PLUGIN_UI_MOUNT_PLACEMENTS },
                "label": { "type": "string", "minLength": 1, "maxLength": 64 },
                "icon": { "type": ["string", "null"], "minLength": 1, "maxLength": 32 },
                "entryPath": { "type": "string", "minLength": 1, "maxLength": 256 },
                "order": { "type": ["integer", "null"] },
                "publicSlug": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
                "allowedPathPrefixes": {
                    "type": "array",
                    "default": [],
                    "maxItems": 16,
                    "items": { "type": "string", "minLength": 1, "maxLength": 256 }
                }
            }
        }
    })
}

fn public_webhooks_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "maxItems": 16,
        "description": "Public webhook routes for apiVersion >= 3 uds-http plugins declaring http.public_webhook.",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "pathPrefix", "methods"],
            "properties": {
                "id": { "type": "string", "minLength": 1, "maxLength": 64 },
                "pathPrefix": { "type": "string", "minLength": 1, "maxLength": 256 },
                "methods": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 6,
                    "uniqueItems": true,
                    "items": {
                        "type": "string",
                        "enum": ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"]
                    }
                }
            }
        }
    })
}

fn v2_scheduled_tasks_schema() -> Value {
    json!({
        "type": "array",
        "default": [],
        "maxItems": 32,
        "items": {
            "type": "object",
            "required": [
                "taskType",
                "ownerType",
                "name",
                "description",
                "defaultSchedule"
            ],
            "properties": {
                "taskType": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "Use PLUGIN_TASK:<slug> for generic v2 plugin tasks."
                },
                "ownerType": { "type": "string", "enum": ["GLOBAL", "LIBRARY"] },
                "name": { "type": "string", "minLength": 1, "maxLength": 256 },
                "description": { "type": "string", "minLength": 1, "maxLength": 1024 },
                "scheduleConfigKey": { "type": "string", "maxLength": 64 },
                "defaultSchedule": { "type": "string", "minLength": 1 },
                "requiredConfigKeys": {
                    "type": "array",
                    "default": [],
                    "items": { "type": "string", "minLength": 1, "maxLength": 64 }
                },
                "ownerConfigKey": { "type": ["string", "null"], "maxLength": 64 },
                "resourceLimit": { "type": "object", "default": {} }
            }
        }
    })
}

fn v2_permissions_schema() -> Value {
    json!({
        "type": "object",
        "default": {},
        "properties": {
            "network": {
                "type": "array",
                "default": [],
                "maxItems": 32,
                "items": { "type": "string", "minLength": 1, "maxLength": 255 }
            },
            "imageHosts": {
                "type": "array",
                "default": [],
                "maxItems": 32,
                "items": { "type": "string", "minLength": 1, "maxLength": 253 }
            },
            "filesystem": {
                "type": "array",
                "default": [],
                "maxItems": 16,
                "items": { "type": "string", "minLength": 1, "maxLength": 64 }
            },
            "hostApi": {
                "type": "array",
                "default": [],
                "maxItems": 16,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "enum": ALL_HOST_API_PERMISSIONS
                }
            }
        }
    })
}

/// Returns the Draft 2020-12 JSON Schema for Lux v2 bidirectional stdio JSON-RPC framing.
pub fn rpc_v2_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://lux.dev/schemas/plugin-rpc.v2.schema.json",
        "title": "Lux Plugin Bidirectional Stdio JSON-RPC Envelope (v2)",
        "description": "Full-duplex newline-delimited JSON framing over stdin/stdout (4 MiB max per frame). Objects with 'method' are requests in either direction; objects with 'result' or 'error' are responses.",
        "oneOf": [
            { "$ref": "#/$defs/request" },
            { "$ref": "#/$defs/response" }
        ],
        "$defs": {
            "request": {
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "method", "params"],
                "properties": {
                    "id": { "type": "string", "minLength": 1 },
                    "method": { "type": "string", "minLength": 1 },
                    "params": {}
                }
            },
            "rpcError": {
                "type": "object",
                "additionalProperties": false,
                "required": ["code", "message"],
                "properties": {
                    "code": { "type": "string", "minLength": 1 },
                    "message": { "type": "string" }
                }
            },
            "response": {
                "type": "object",
                "additionalProperties": false,
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "minLength": 1 },
                    "result": {},
                    "error": { "$ref": "#/$defs/rpcError" }
                },
                "oneOf": [
                    { "required": ["result"] },
                    { "required": ["error"] }
                ]
            },
            "hostToPluginMethods": {
                "enum": [
                    PLUGIN_HELLO_METHOD,
                    PLUGIN_HEALTH_METHOD,
                    PLUGIN_SHUTDOWN_METHOD,
                    PLUGIN_CONFIG_CHANGED_METHOD,
                    EVENT_DISPATCH_METHOD,
                    TASK_RUN_METHOD,
                    TASK_CANCEL_METHOD,
                    SUBTITLE_SEARCH_METHOD,
                    SUBTITLE_DOWNLOAD_METHOD,
                    QUOTA_RESERVE_METHOD,
                    QUOTA_COMMIT_METHOD,
                    QUOTA_REFUND_METHOD,
                    QUOTA_BALANCE_METHOD
                ]
            },
            "pluginToHostMethods": {
                "enum": [
                    HOST_KV_GET_METHOD,
                    HOST_KV_SET_METHOD,
                    HOST_KV_DELETE_METHOD,
                    HOST_KV_LIST_METHOD,
                    HOST_LIBRARY_LIST_METHOD,
                    HOST_ITEM_GET_METHOD,
                    HOST_ITEM_LIST_METHOD,
                    HOST_PLAYBACK_USER_STATE_METHOD,
                    HOST_PLAYBACK_MARK_PLAYED_METHOD,
                    HOST_PLAYBACK_UPDATE_PROGRESS_METHOD,
                    HOST_SIDECAR_WRITE_SUBTITLE_METHOD,
                    HOST_SIDECAR_WRITE_DANMAKU_METHOD,
                    HOST_ITEM_UPSERT_CHAPTERS_METHOD,
                    HOST_ITEM_UPSERT_RATINGS_METHOD,
                    HOST_TASK_REPORT_PROGRESS_METHOD,
                    HOST_STRM_UPSERT_METHOD,
                    HOST_STRM_DELETE_METHOD,
                    HOST_STRM_TRIGGER_SCAN_METHOD,
                    HOST_METADATA_SEARCH_METHOD,
                    HOST_USERS_GET_METHOD,
                    HOST_USERS_LIST_METHOD,
                    HOST_USERS_RESOLVE_BY_USERNAME_METHOD,
                    HOST_USERS_CREATE_METHOD,
                    HOST_USERS_SET_EXPIRATION_METHOD,
                    HOST_USERS_SET_BAN_STATE_METHOD,
                    HOST_USERS_SET_GROUP_METHOD,
                    HOST_NOTIFICATIONS_SEND_METHOD,
                    HOST_RUNTIME_PUBLIC_BASE_URL_METHOD,
                    HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD,
                    HOST_P115_LIST_ACCOUNTS_METHOD,
                    HOST_P115_GET_ACCOUNT_PROFILE_METHOD,
                    HOST_P115_CREATE_DIR_METHOD,
                    HOST_P115_LIST_SHARE_RECURSIVE_METHOD,
                    HOST_P115_SHARE_RECEIVE_METHOD,
                    HOST_P115_SHARE_SEND_METHOD,
                    HOST_P115_LIST_DIR_FILES_METHOD,
                    HOST_P115_LIST_DIR_ENTRIES_METHOD,
                    HOST_P115_LIST_DIR_RECURSIVE_METHOD,
                    HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD,
                    HOST_P115_DELETE_FILES_METHOD,
                    HOST_P115_CLEAN_RECYCLE_BIN_METHOD
                ]
            },
            "helloResult": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "version": { "type": "string" },
                    "apiVersion": { "type": "integer", "minimum": 1 },
                    "protocolVersion": { "type": "integer", "minimum": 1 },
                    "maxInflight": { "type": "integer", "minimum": 1 },
                    "supportsConfigReload": { "type": "boolean" },
                    "supportsBidirectionalRpc": { "type": "boolean" },
                    "capabilities": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{manifest_v1_schema, manifest_v2_schema, rpc_v1_schema, rpc_v2_schema};

    #[test]
    fn schemas_are_well_formed_draft_2020_12_documents() {
        let manifest = manifest_v1_schema();
        assert_eq!(
            manifest["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(manifest["properties"]["apiVersion"]["const"], 1);
        assert_eq!(manifest["properties"]["formatVersion"]["const"], 1);
        assert!(manifest["properties"]["scheduledTasks"].is_object());
        assert!(manifest["properties"]["embyRoutes"].is_object());
        assert!(manifest["properties"]["icon"].is_object());

        let rpc = rpc_v1_schema();
        assert_eq!(
            rpc["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert!(rpc["$defs"]["request"].is_object());
        assert!(rpc["$defs"]["response"].is_object());
        assert!(rpc["$defs"]["helloResult"].is_object());
        assert!(rpc["$defs"]["healthResult"].is_object());
        assert!(rpc["$defs"]["shutdownResult"].is_object());

        let manifest_v2 = manifest_v2_schema();
        assert_eq!(
            manifest_v2["properties"]["apiVersion"]["enum"],
            serde_json::json!([2, 3])
        );
        assert!(manifest_v2["properties"]["subscribedEvents"].is_object());
        assert!(manifest_v2["properties"]["permissions"]["properties"]["hostApi"].is_object());
        assert!(manifest_v2["properties"]["icon"].is_object());
        assert!(manifest_v2["properties"]["compatibleEditions"].is_object());
        assert!(manifest_v2["properties"]["runtime"]["properties"]["transport"].is_object());
        let config_types = manifest_v2["properties"]["configFields"]["items"]["properties"]["type"]
            ["enum"]
            .as_array()
            .expect("config field type enum");
        assert!(config_types.contains(&serde_json::json!("toggle")));
        assert!(!config_types.contains(&serde_json::json!("boolean")));
        assert!(!config_types.contains(&serde_json::json!("multiselect")));

        let rpc_v2 = rpc_v2_schema();
        assert!(rpc_v2["$defs"]["hostToPluginMethods"].is_object());
        assert!(rpc_v2["$defs"]["pluginToHostMethods"].is_object());
    }
}
