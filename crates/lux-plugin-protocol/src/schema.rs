//! Canonical JSON Schema (Draft 2020-12) definitions for Lux plugin manifests and stdio RPC
//! envelopes.
//!
//! External plugin authors using Python, TypeScript, Go, or Rust can export these schemas with
//! `lux-plugin schema` for IDE autocompletion and CI validation.

use serde_json::{Value, json};

use crate::{
    MEDIA_SOURCE_KIND_LOCAL_FILE, MEDIA_SOURCE_KIND_STRM_URL, PLUGIN_API_VERSION,
    PLUGIN_CATEGORY_MEDIA, PLUGIN_CATEGORY_MIGRATION, PLUGIN_CATEGORY_NETWORK,
    PLUGIN_CATEGORY_NOTIFICATION, PLUGIN_CATEGORY_SCRAPER, PLUGIN_CATEGORY_UTILITY,
    PLUGIN_FORMAT_VERSION, PLUGIN_HEALTH_METHOD, PLUGIN_HELLO_METHOD, PLUGIN_SHUTDOWN_METHOD,
    PLUGIN_TYPE_CHAPTER_DETECTOR, PLUGIN_TYPE_DANMAKU, PLUGIN_TYPE_DATA_MIGRATION,
    PLUGIN_TYPE_IP_LOCATION, PLUGIN_TYPE_LOGIN_BACKGROUND, PLUGIN_TYPE_MEDIA_PROBE,
    PLUGIN_TYPE_METADATA, PLUGIN_TYPE_NOTIFICATION, PLUGIN_TYPE_STRM_RESOLVER,
};

pub const MANIFEST_SCHEMA_FILENAME: &str = "plugin-manifest.v1.schema.json";
pub const RPC_SCHEMA_FILENAME: &str = "plugin-rpc.v1.schema.json";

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

fn runtime_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "entrypoint"],
        "properties": {
            "kind": { "type": "string", "enum": ["process"] },
            "entrypoint": {
                "type": "string",
                "minLength": 1,
                "description": "Relative path to the executable inside the plugin package."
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
                    "enum": ["text", "password", "number", "boolean", "select", "multiselect", "image", "textarea"]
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

#[cfg(test)]
mod tests {
    use super::{manifest_v1_schema, rpc_v1_schema};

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
    }
}
