pub mod scaffold;

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use lux_plugin_protocol::{
    ALL_HOST_API_PERMISSIONS, HOST_ITEM_GET_METHOD, HOST_ITEM_LIST_METHOD,
    HOST_ITEM_UPSERT_CHAPTERS_METHOD, HOST_ITEM_UPSERT_RATINGS_METHOD, HOST_KV_DELETE_METHOD,
    HOST_KV_GET_METHOD, HOST_KV_LIST_METHOD, HOST_KV_SET_METHOD, HOST_LIBRARY_LIST_METHOD,
    HOST_METADATA_SEARCH_METHOD, HOST_PERMISSION_DENIED_CODE, HOST_PLAYBACK_MARK_PLAYED_METHOD,
    HOST_PLAYBACK_UPDATE_PROGRESS_METHOD, HOST_PLAYBACK_USER_STATE_METHOD,
    HOST_RPC_NOT_ENABLED_CODE, HOST_SIDECAR_WRITE_DANMAKU_METHOD,
    HOST_SIDECAR_WRITE_SUBTITLE_METHOD, HOST_STRM_DELETE_METHOD, HOST_STRM_TRIGGER_SCAN_METHOD,
    HOST_STRM_UPSERT_METHOD, HOST_TASK_REPORT_PROGRESS_METHOD, HostMetadataSearchResult,
    HostStrmDeleteResult, HostStrmTriggerScanResult, HostStrmUpsertResult, PLUGIN_API_VERSION_V2,
    PLUGIN_HEALTH_METHOD, PLUGIN_HELLO_METHOD, PLUGIN_SHUTDOWN_METHOD, PluginHealthRpcResult,
    PluginHelloRpcRequest, PluginHelloRpcResult, PluginManifest, PluginRequest, PluginResponse,
    PluginShutdownRpcResult, PluginWireMessage, required_host_api_permission,
    schema::{
        MANIFEST_SCHEMA_FILENAME, MANIFEST_V2_SCHEMA_FILENAME, RPC_SCHEMA_FILENAME,
        RPC_V2_SCHEMA_FILENAME, manifest_v1_schema, manifest_v2_schema, rpc_v1_schema,
        rpc_v2_schema,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

const MAX_PLUGIN_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PLUGIN_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PLUGIN_FILES: usize = 512;
const MAX_PLUGIN_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_PLUGIN_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationSummary {
    pub plugin_id: String,
    pub version: String,
    pub plugin_type: String,
    pub api_version: u32,
    pub capabilities: Vec<String>,
    pub entrypoint: String,
    pub checked_files: usize,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConformanceCheck {
    pub name: &'static str,
    pub status: &'static str,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConformanceReport {
    pub plugin_id: String,
    pub passed: bool,
    pub checks: Vec<ConformanceCheck>,
}

pub fn validate_plugin_path(target: &Path) -> Result<ValidationSummary, String> {
    let metadata = fs::metadata(target)
        .map_err(|error| format!("cannot inspect {}: {error}", target.display()))?;
    if metadata.is_dir() {
        validate_plugin_directory(target)
    } else if target.file_name().and_then(|name| name.to_str()) == Some("manifest.json") {
        let dir = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        validate_plugin_directory(dir)
    } else if target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        validate_plugin_zip(target)
    } else {
        Err(format!(
            "unsupported target {}: pass a plugin directory, manifest.json, or .zip package",
            target.display()
        ))
    }
}

fn validate_plugin_directory(dir: &Path) -> Result<ValidationSummary, String> {
    let manifest_path = dir.join("manifest.json");
    let manifest = read_and_validate_manifest(&manifest_path)?;
    let entrypoint_rel = parse_safe_relative_path(&manifest.runtime.entrypoint)?;
    let entrypoint_path = dir.join(&entrypoint_rel);
    let entrypoint_meta = fs::metadata(&entrypoint_path).map_err(|error| {
        format!(
            "manifest runtime.entrypoint '{}' is missing or unreadable: {error}",
            manifest.runtime.entrypoint
        )
    })?;
    if !entrypoint_meta.is_file() {
        return Err(format!(
            "manifest runtime.entrypoint '{}' is not a regular file",
            manifest.runtime.entrypoint
        ));
    }

    let mut warnings = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if entrypoint_meta.permissions().mode() & 0o111 == 0 {
            warnings.push(format!(
                "entrypoint '{}' is not marked executable (+x)",
                manifest.runtime.entrypoint
            ));
        }
    }

    let mut checked_files = 0;
    for entry in &manifest.files {
        let rel = parse_safe_relative_path(&entry.path.to_string_lossy())?;
        let file_path = dir.join(&rel);
        let digest = sha256_file(&file_path).map_err(|error| {
            format!(
                "manifest file '{}' could not be hashed: {error}",
                entry.path.display()
            )
        })?;
        if !digest.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!(
                "sha256 mismatch for '{}': expected {}, actual {}",
                entry.path.display(),
                entry.sha256,
                digest
            ));
        }
        checked_files += 1;
    }

    Ok(ValidationSummary {
        plugin_id: manifest.id,
        version: manifest.version,
        plugin_type: manifest.plugin_type,
        api_version: manifest.api_version,
        capabilities: manifest.capabilities,
        entrypoint: manifest.runtime.entrypoint,
        checked_files,
        warnings,
    })
}

fn validate_plugin_zip(archive_path: &Path) -> Result<ValidationSummary, String> {
    validate_plugin_zip_with_limits(
        archive_path,
        MAX_PLUGIN_MANIFEST_BYTES,
        MAX_PLUGIN_UNCOMPRESSED_BYTES,
    )
}

fn validate_plugin_zip_with_limits(
    archive_path: &Path,
    max_manifest_bytes: u64,
    max_uncompressed_bytes: u64,
) -> Result<ValidationSummary, String> {
    let metadata = fs::metadata(archive_path)
        .map_err(|error| format!("cannot inspect archive {}: {error}", archive_path.display()))?;
    if metadata.len() > MAX_PLUGIN_ARCHIVE_BYTES {
        return Err(format!(
            "archive exceeds maximum size of {} bytes",
            MAX_PLUGIN_ARCHIVE_BYTES
        ));
    }
    let file = File::open(archive_path)
        .map_err(|error| format!("cannot open archive {}: {error}", archive_path.display()))?;
    let mut archive =
        ZipArchive::new(file).map_err(|error| format!("invalid zip archive: {error}"))?;
    if archive.len() > MAX_PLUGIN_FILES {
        return Err(format!(
            "archive contains {} entries (limit: {})",
            archive.len(),
            MAX_PLUGIN_FILES
        ));
    }

    let mut total_uncompressed = 0_u64;
    let mut manifest_bytes = None;
    let mut entry_hashes = std::collections::HashMap::<PathBuf, String>::new();

    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("failed reading archive entry {index}: {error}"))?;
        let rel = parse_safe_relative_path(entry.name())?;
        if entry.is_dir() {
            continue;
        }
        let remaining_budget = max_uncompressed_bytes.saturating_sub(total_uncompressed);
        if entry.size() > remaining_budget {
            return Err(format!(
                "archive uncompressed size exceeds {max_uncompressed_bytes} bytes"
            ));
        }
        if rel == Path::new("manifest.json") {
            if manifest_bytes.is_some() {
                return Err("archive contains duplicate entry 'manifest.json'".to_owned());
            }
            if entry.size() > max_manifest_bytes {
                return Err(format!(
                    "manifest.json exceeds {max_manifest_bytes} byte limit"
                ));
            }
            let manifest_cap = max_manifest_bytes.min(remaining_budget);
            let mut bytes = Vec::new();
            entry
                .take(manifest_cap.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|error| format!("failed reading manifest.json: {error}"))?;
            let actual_len = bytes.len() as u64;
            if actual_len > max_manifest_bytes {
                return Err(format!(
                    "manifest.json exceeds {max_manifest_bytes} byte limit"
                ));
            }
            if actual_len > remaining_budget {
                return Err(format!(
                    "archive uncompressed size exceeds {max_uncompressed_bytes} bytes"
                ));
            }
            total_uncompressed = total_uncompressed
                .checked_add(actual_len)
                .ok_or_else(|| "archive uncompressed size overflow".to_owned())?;
            manifest_bytes = Some(bytes);
        } else {
            if entry_hashes.contains_key(&rel) {
                return Err(format!(
                    "archive contains duplicate entry '{}'",
                    rel.display()
                ));
            }
            let mut limited = entry.take(remaining_budget.saturating_add(1));
            let mut hasher = Sha256::new();
            let mut buf = [0_u8; 8192];
            let mut entry_bytes = 0_u64;
            loop {
                let n = limited
                    .read(&mut buf)
                    .map_err(|error| format!("failed hashing '{}': {error}", rel.display()))?;
                if n == 0 {
                    break;
                }
                entry_bytes = entry_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "archive uncompressed size overflow".to_owned())?;
                if entry_bytes > remaining_budget {
                    return Err(format!(
                        "archive uncompressed size exceeds {max_uncompressed_bytes} bytes"
                    ));
                }
                hasher.update(&buf[..n]);
            }
            total_uncompressed = total_uncompressed
                .checked_add(entry_bytes)
                .ok_or_else(|| "archive uncompressed size overflow".to_owned())?;
            entry_hashes.insert(rel, hex_encode(&hasher.finalize()));
        }
    }

    let manifest_bytes =
        manifest_bytes.ok_or_else(|| "archive is missing manifest.json".to_owned())?;
    let value: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("manifest.json is not valid JSON: {error}"))?;
    let manifest = PluginManifest::from_value(value)
        .map_err(|error| format!("manifest validation failed: {error}"))?;

    let entrypoint_rel = parse_safe_relative_path(&manifest.runtime.entrypoint)?;
    if !entry_hashes.contains_key(&entrypoint_rel) {
        return Err(format!(
            "archive is missing runtime.entrypoint '{}'",
            manifest.runtime.entrypoint
        ));
    }

    let mut checked_files = 0;
    for entry in &manifest.files {
        let rel = parse_safe_relative_path(&entry.path.to_string_lossy())?;
        let actual = entry_hashes
            .get(&rel)
            .ok_or_else(|| format!("archive is missing manifest file '{}'", rel.display()))?;
        if !actual.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!(
                "sha256 mismatch for '{}': expected {}, actual {}",
                rel.display(),
                entry.sha256,
                actual
            ));
        }
        checked_files += 1;
    }

    Ok(ValidationSummary {
        plugin_id: manifest.id,
        version: manifest.version,
        plugin_type: manifest.plugin_type,
        api_version: manifest.api_version,
        capabilities: manifest.capabilities,
        entrypoint: manifest.runtime.entrypoint,
        checked_files,
        warnings: Vec::new(),
    })
}

pub fn export_schemas(out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(out_dir)
        .map_err(|error| format!("cannot create {}: {error}", out_dir.display()))?;
    let files = [
        (MANIFEST_SCHEMA_FILENAME, manifest_v1_schema()),
        (RPC_SCHEMA_FILENAME, rpc_v1_schema()),
        (MANIFEST_V2_SCHEMA_FILENAME, manifest_v2_schema()),
        (RPC_V2_SCHEMA_FILENAME, rpc_v2_schema()),
    ];
    let mut written = Vec::with_capacity(files.len());
    for (filename, schema) in files {
        let path = out_dir.join(filename);
        let mut encoded = serde_json::to_string_pretty(&schema)
            .map_err(|error| format!("failed serializing {filename}: {error}"))?;
        encoded.push('\n');
        fs::write(&path, encoded)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        written.push(path);
    }
    Ok(written)
}

struct MockHostSession {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout_rx: mpsc::Receiver<Result<Vec<u8>, String>>,
    next_id: u64,
    plugin_id: String,
    api_version: u32,
    granted_host_api: Vec<String>,
    supports_bidirectional_rpc: bool,
    kv: BTreeMap<String, Value>,
}

impl MockHostSession {
    fn spawn(
        plugin_dir: &Path,
        manifest: &PluginManifest,
        config_path: Option<&Path>,
        echo_stderr: bool,
    ) -> Result<Self, String> {
        let root_path = fs::canonicalize(plugin_dir)
            .map_err(|error| format!("cannot resolve {}: {error}", plugin_dir.display()))?;
        let entrypoint = root_path.join(parse_safe_relative_path(&manifest.runtime.entrypoint)?);
        let mut command = Command::new(&entrypoint);
        command
            .current_dir(&root_path)
            .env("LUX_PLUGIN_ID", &manifest.id)
            .env(
                "LUX_PLUGIN_PROTOCOL_VERSION",
                manifest.api_version.to_string(),
            )
            .env_remove("LUX_CONFIG_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(config_path) = config_path {
            let abs = if config_path.is_absolute() {
                config_path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map_err(|error| format!("cannot determine cwd: {error}"))?
                    .join(config_path)
            };
            command.env("LUX_PLUGIN_CONFIG_PATH", abs);
        } else {
            command.env_remove("LUX_PLUGIN_CONFIG_PATH");
        }

        let mut child = command.spawn().map_err(|error| {
            format!(
                "failed to launch entrypoint {}: {error}",
                entrypoint.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "plugin stdin was not piped".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "plugin stdout was not piped".to_owned())?;
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if echo_stderr {
                        eprintln!("[plugin stderr] {line}");
                    }
                }
            });
        }

        let (stdout_tx, stdout_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match read_bounded_line_sync(&mut reader, &mut line, MAX_PLUGIN_RESPONSE_BYTES) {
                    Ok(0) => break,
                    Ok(_) => {
                        if stdout_tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = stdout_tx.send(Err(error));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout_rx,
            next_id: 1,
            plugin_id: manifest.id.clone(),
            api_version: manifest.api_version,
            granted_host_api: manifest.permissions.host_api.clone(),
            supports_bidirectional_rpc: false,
            kv: BTreeMap::new(),
        })
    }

    fn write_json_bytes(&mut self, mut line: Vec<u8>) -> Result<(), String> {
        line.push(b'\n');
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "plugin stdin already closed".to_owned())?;
        stdin
            .write_all(&line)
            .and_then(|()| stdin.flush())
            .map_err(|error| format!("failed writing to plugin stdin: {error}"))
    }

    fn handle_mock_host_rpc(&mut self, request: PluginRequest) -> PluginResponse {
        if self.api_version < PLUGIN_API_VERSION_V2 || !self.supports_bidirectional_rpc {
            return PluginResponse::error(
                request.id,
                HOST_RPC_NOT_ENABLED_CODE,
                "bidirectional Host RPC requires apiVersion 2 and supportsBidirectionalRpc in plugin.hello",
            );
        }
        let Some(required) = required_host_api_permission(&request.method) else {
            return PluginResponse::error(
                request.id,
                "METHOD_NOT_FOUND",
                format!("unknown host RPC method: {}", request.method),
            );
        };
        if !self.granted_host_api.iter().any(|perm| perm == required) {
            return PluginResponse::error(
                request.id,
                HOST_PERMISSION_DENIED_CODE,
                format!("missing hostApi permission '{required}'"),
            );
        }
        match request.method.as_str() {
            HOST_KV_GET_METHOD => {
                let Some(key) = request.params.get("key").and_then(Value::as_str) else {
                    return PluginResponse::error(request.id, "INVALID_PARAMS", "key is required");
                };
                match self.kv.get(key) {
                    Some(value) => PluginResponse::ok(
                        request.id,
                        json!({ "found": true, "value": value, "updatedAt": 1700000000 }),
                    ),
                    None => PluginResponse::ok(
                        request.id,
                        json!({ "found": false, "value": null, "updatedAt": null }),
                    ),
                }
            }
            HOST_KV_SET_METHOD => {
                let Some(key) = request.params.get("key").and_then(Value::as_str) else {
                    return PluginResponse::error(request.id, "INVALID_PARAMS", "key is required");
                };
                let value = request.params.get("value").cloned().unwrap_or(Value::Null);
                let bytes = serde_json::to_vec(&value).map(|v| v.len()).unwrap_or(0);
                self.kv.insert(key.to_owned(), value);
                PluginResponse::ok(request.id, json!({ "ok": true, "bytes": bytes }))
            }
            HOST_KV_DELETE_METHOD => {
                let Some(key) = request.params.get("key").and_then(Value::as_str) else {
                    return PluginResponse::error(request.id, "INVALID_PARAMS", "key is required");
                };
                let deleted = self.kv.remove(key).is_some();
                PluginResponse::ok(request.id, json!({ "deleted": deleted }))
            }
            HOST_KV_LIST_METHOD => {
                let prefix = request.params.get("prefix").and_then(Value::as_str);
                let keys = self
                    .kv
                    .iter()
                    .filter(|(k, _)| prefix.is_none_or(|p| k.starts_with(p)))
                    .map(|(k, v)| {
                        json!({
                            "key": k,
                            "bytes": serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0),
                            "updatedAt": 1700000000
                        })
                    })
                    .collect::<Vec<_>>();
                PluginResponse::ok(request.id, json!({ "keys": keys, "nextCursor": null }))
            }
            HOST_LIBRARY_LIST_METHOD => PluginResponse::ok(
                request.id,
                json!({
                    "libraries": [{
                        "id": "lib-mock-1",
                        "name": "Mock Movies",
                        "libraryType": "MOVIE",
                        "enabled": true
                    }]
                }),
            ),
            HOST_ITEM_GET_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                PluginResponse::ok(
                    request.id,
                    json!({
                        "item": {
                            "id": item_id,
                            "libraryId": "lib-mock-1",
                            "itemType": "MOVIE",
                            "title": "Mock Movie",
                            "productionYear": 2024,
                            "providerIds": { "tmdb": "603" },
                            "addedAt": 1700000000
                        }
                    }),
                )
            }
            HOST_ITEM_LIST_METHOD => PluginResponse::ok(
                request.id,
                json!({
                    "items": [{
                        "id": "item-mock-1",
                        "libraryId": "lib-mock-1",
                        "itemType": "MOVIE",
                        "title": "Mock Movie",
                        "productionYear": 2024,
                        "providerIds": { "tmdb": "603" },
                        "addedAt": 1700000000
                    }],
                    "total": 1
                }),
            ),
            HOST_PLAYBACK_USER_STATE_METHOD => {
                let user_id = request
                    .params
                    .get("userId")
                    .and_then(Value::as_str)
                    .unwrap_or("user-mock-1");
                PluginResponse::ok(request.id, json!({ "userId": user_id, "states": [] }))
            }
            HOST_PLAYBACK_MARK_PLAYED_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                let played = request
                    .params
                    .get("played")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                PluginResponse::ok(
                    request.id,
                    json!({ "ok": true, "itemId": item_id, "played": played, "positionTicks": 0 }),
                )
            }
            HOST_PLAYBACK_UPDATE_PROGRESS_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                let position_ticks = request
                    .params
                    .get("positionTicks")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let played = request
                    .params
                    .get("played")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                PluginResponse::ok(
                    request.id,
                    json!({
                        "ok": true,
                        "itemId": item_id,
                        "played": played,
                        "positionTicks": position_ticks
                    }),
                )
            }
            HOST_SIDECAR_WRITE_SUBTITLE_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                let language = request
                    .params
                    .get("language")
                    .and_then(Value::as_str)
                    .unwrap_or("zh-cn");
                let format = request
                    .params
                    .get("format")
                    .and_then(Value::as_str)
                    .unwrap_or("srt");
                let bytes = request
                    .params
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::len)
                    .unwrap_or(0);
                PluginResponse::ok(
                    request.id,
                    json!({
                        "ok": true,
                        "itemId": item_id,
                        "mediaSourceId": "source-mock-1",
                        "language": language,
                        "format": format,
                        "bytes": bytes,
                        "streamIndex": 1
                    }),
                )
            }
            HOST_SIDECAR_WRITE_DANMAKU_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                let bytes = request
                    .params
                    .get("xml")
                    .and_then(Value::as_str)
                    .map(str::len)
                    .unwrap_or(0);
                PluginResponse::ok(
                    request.id,
                    json!({
                        "ok": true,
                        "itemId": item_id,
                        "mediaSourceId": "source-mock-1",
                        "bytes": bytes
                    }),
                )
            }
            HOST_ITEM_UPSERT_CHAPTERS_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                let count = request
                    .params
                    .get("chapters")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                PluginResponse::ok(
                    request.id,
                    json!({
                        "ok": true,
                        "itemId": item_id,
                        "mediaSourceId": "source-mock-1",
                        "count": count
                    }),
                )
            }
            HOST_ITEM_UPSERT_RATINGS_METHOD => {
                let item_id = request
                    .params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("item-mock-1");
                let rating = request.params.get("rating").and_then(Value::as_f64);
                let count = request
                    .params
                    .get("ratings")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(1);
                PluginResponse::ok(
                    request.id,
                    json!({
                        "ok": true,
                        "itemId": item_id,
                        "updatedRating": rating.unwrap_or(8.5),
                        "ratingsCount": count
                    }),
                )
            }
            HOST_TASK_REPORT_PROGRESS_METHOD => {
                PluginResponse::ok(request.id, json!({ "accepted": true }))
            }
            HOST_STRM_UPSERT_METHOD => {
                let library_id = request
                    .params
                    .get("libraryId")
                    .and_then(Value::as_str)
                    .unwrap_or("lib-mock-1")
                    .to_owned();
                let relative_path = request
                    .params
                    .get("relativePath")
                    .and_then(Value::as_str)
                    .unwrap_or("Movie/demo.strm")
                    .to_owned();
                let bytes = request
                    .params
                    .get("content")
                    .and_then(Value::as_str)
                    .map_or(42, |content| content.len() + 1);
                let result = HostStrmUpsertResult {
                    ok: true,
                    library_id,
                    relative_path,
                    bytes,
                    created: true,
                };
                PluginResponse::ok(
                    request.id,
                    serde_json::to_value(result).unwrap_or_else(|_| json!({})),
                )
            }
            HOST_STRM_DELETE_METHOD => {
                let library_id = request
                    .params
                    .get("libraryId")
                    .and_then(Value::as_str)
                    .unwrap_or("lib-mock-1")
                    .to_owned();
                let relative_path = request
                    .params
                    .get("relativePath")
                    .and_then(Value::as_str)
                    .unwrap_or("Movie/demo.strm")
                    .to_owned();
                let result = HostStrmDeleteResult {
                    ok: true,
                    deleted: true,
                    library_id,
                    relative_path,
                };
                PluginResponse::ok(
                    request.id,
                    serde_json::to_value(result).unwrap_or_else(|_| json!({})),
                )
            }
            HOST_STRM_TRIGGER_SCAN_METHOD => {
                let library_id = request
                    .params
                    .get("libraryId")
                    .and_then(Value::as_str)
                    .unwrap_or("lib-mock-1")
                    .to_owned();
                let paths_count = request
                    .params
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let deleted_paths_count = request
                    .params
                    .get("deletedPaths")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let result = HostStrmTriggerScanResult {
                    ok: true,
                    library_id,
                    job_id: Some("job-mock-1".to_owned()),
                    queued_paths: paths_count + deleted_paths_count,
                };
                PluginResponse::ok(
                    request.id,
                    serde_json::to_value(result).unwrap_or_else(|_| json!({})),
                )
            }
            HOST_METADATA_SEARCH_METHOD => {
                let result = HostMetadataSearchResult {
                    provider_key: "tmdb".to_owned(),
                    items: Vec::new(),
                };
                PluginResponse::ok(
                    request.id,
                    serde_json::to_value(result).unwrap_or_else(|_| json!({})),
                )
            }
            _ => PluginResponse::error(request.id, "METHOD_NOT_FOUND", "unknown host RPC method"),
        }
    }

    fn hello_params(&self) -> Value {
        if self.api_version >= PLUGIN_API_VERSION_V2 {
            serde_json::to_value(PluginHelloRpcRequest {
                host_version: env!("CARGO_PKG_VERSION").to_owned(),
                protocol_version: PLUGIN_API_VERSION_V2,
                plugin_id: self.plugin_id.clone(),
                granted_permissions: self.granted_host_api.clone(),
                host_capabilities: ALL_HOST_API_PERMISSIONS
                    .iter()
                    .map(|p| (*p).to_owned())
                    .collect(),
            })
            .unwrap_or_else(|_| json!({}))
        } else {
            json!({})
        }
    }

    fn handshake_if_v2(&mut self, timeout: Duration) {
        if self.api_version < PLUGIN_API_VERSION_V2 {
            return;
        }
        let params = self.hello_params();
        if let Ok(response) = self.call(PLUGIN_HELLO_METHOD, params, timeout)
            && response.error.is_none()
            && let Some(result) = response.result
            && let Ok(hello) = serde_json::from_value::<PluginHelloRpcResult>(result)
        {
            self.supports_bidirectional_rpc = hello.supports_bidirectional_rpc;
        }
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<PluginResponse, String> {
        let id = format!("cli-{}", self.next_id);
        self.next_id += 1;
        let request = PluginRequest::new(id.clone(), method, params);
        let bytes = serde_json::to_vec(&request)
            .map_err(|error| format!("failed encoding request: {error}"))?;
        self.write_json_bytes(bytes)?;

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out after {} ms waiting for '{method}'",
                    timeout.as_millis()
                ));
            }
            let raw = self
                .stdout_rx
                .recv_timeout(remaining)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => {
                        format!(
                            "timed out after {} ms waiting for '{method}'",
                            timeout.as_millis()
                        )
                    }
                    mpsc::RecvTimeoutError::Disconnected => {
                        format!("plugin closed stdout before answering '{method}'")
                    }
                })??;

            let message = PluginWireMessage::from_slice(&raw)
                .map_err(|error| format!("stdout line is not a valid RPC JSON frame: {error}"))?;
            match message {
                PluginWireMessage::Request(host_req) => {
                    let reply = self.handle_mock_host_rpc(host_req);
                    let bytes = serde_json::to_vec(&reply)
                        .map_err(|error| format!("failed encoding host RPC reply: {error}"))?;
                    self.write_json_bytes(bytes)?;
                }
                PluginWireMessage::Response(response) => {
                    if response.id != id {
                        return Err(format!(
                            "response id mismatch: expected '{id}', got '{}'",
                            response.id
                        ));
                    }
                    if response.result.is_none() && response.error.is_none() {
                        return Err("response contains neither result nor error".to_owned());
                    }
                    return Ok(response);
                }
            }
        }
    }

    fn shutdown(mut self) -> Result<bool, String> {
        let shutdown_resp = self.call(
            PLUGIN_SHUTDOWN_METHOD,
            json!({}),
            Duration::from_millis(500),
        );
        let supported = match shutdown_resp {
            Ok(response) if response.error.is_none() => {
                if let Some(result) = response.result {
                    let _: PluginShutdownRpcResult = serde_json::from_value(result)
                        .map_err(|error| format!("invalid plugin.shutdown result: {error}"))?;
                }
                true
            }
            Ok(response)
                if response
                    .error
                    .as_ref()
                    .is_some_and(|error| is_unsupported_error_code(&error.code)) =>
            {
                false
            }
            Ok(response) => {
                let error = response.error.expect("error checked above");
                return Err(format!(
                    "plugin.shutdown returned error {}: {}",
                    error.code, error.message
                ));
            }
            Err(_) => false,
        };
        let _ = self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(supported)
    }
}

impl Drop for MockHostSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn dev_call(
    plugin_dir: &Path,
    method: &str,
    params: Value,
    config_path: Option<&Path>,
    timeout: Duration,
    echo_stderr: bool,
) -> Result<PluginResponse, String> {
    let dir = resolve_plugin_dir(plugin_dir);
    let _ = validate_plugin_directory(&dir)?;
    let manifest = read_and_validate_manifest(&dir.join("manifest.json"))?;
    let mut session = MockHostSession::spawn(&dir, &manifest, config_path, echo_stderr)?;
    if method != PLUGIN_HELLO_METHOD && method != PLUGIN_SHUTDOWN_METHOD {
        session.handshake_if_v2(timeout);
    }
    let response = session.call(method, params, timeout)?;
    let _ = session.shutdown();
    Ok(response)
}

pub fn run_conformance(
    plugin_dir: &Path,
    config_path: Option<&Path>,
    timeout: Duration,
) -> Result<ConformanceReport, String> {
    let dir = resolve_plugin_dir(plugin_dir);
    let summary = validate_plugin_directory(&dir)?;
    let manifest = read_and_validate_manifest(&dir.join("manifest.json"))?;

    let mut checks = vec![ConformanceCheck {
        name: "manifest.valid",
        status: "pass",
        detail: format!(
            "{} v{} (type={}, apiVersion={})",
            summary.plugin_id, summary.version, summary.plugin_type, summary.api_version
        ),
    }];

    let mut session = MockHostSession::spawn(&dir, &manifest, config_path, false)?;
    let mut passed = true;

    // 1. Unknown method must return a well-formed PluginResponse with an error code.
    match session.call("__lux_conformance_unknown_method__", json!({}), timeout) {
        Ok(response) => {
            if let Some(error) = response.error {
                if error.code.trim().is_empty() {
                    passed = false;
                    checks.push(ConformanceCheck {
                        name: "rpc.unknown_method",
                        status: "fail",
                        detail: "error.code is empty".to_owned(),
                    });
                } else {
                    checks.push(ConformanceCheck {
                        name: "rpc.unknown_method",
                        status: "pass",
                        detail: format!("returned structured error {}", error.code),
                    });
                }
            } else {
                passed = false;
                checks.push(ConformanceCheck {
                    name: "rpc.unknown_method",
                    status: "fail",
                    detail: "unknown method unexpectedly succeeded without error".to_owned(),
                });
            }
        }
        Err(error) => {
            passed = false;
            checks.push(ConformanceCheck {
                name: "rpc.unknown_method",
                status: "fail",
                detail: error,
            });
        }
    }

    // 2. Optional plugin.hello (v2 plugins receive PluginHelloRpcRequest)
    let hello_params = session.hello_params();
    match session.call(PLUGIN_HELLO_METHOD, hello_params, timeout) {
        Ok(response) => {
            if let Some(error) = response.error {
                if is_unsupported_error_code(&error.code) {
                    checks.push(ConformanceCheck {
                        name: "lifecycle.hello",
                        status: "skip",
                        detail: format!("not implemented ({})", error.code),
                    });
                } else {
                    passed = false;
                    checks.push(ConformanceCheck {
                        name: "lifecycle.hello",
                        status: "fail",
                        detail: format!("error {}: {}", error.code, error.message),
                    });
                }
            } else if let Some(result) = response.result {
                match serde_json::from_value::<PluginHelloRpcResult>(result) {
                    Ok(hello) => {
                        session.supports_bidirectional_rpc = hello.supports_bidirectional_rpc;
                        checks.push(ConformanceCheck {
                            name: "lifecycle.hello",
                            status: "pass",
                            detail: format!(
                                "id={:?}, apiVersion={:?}, bidirectional={}",
                                hello.id, hello.api_version, hello.supports_bidirectional_rpc
                            ),
                        });
                    }
                    Err(error) => {
                        passed = false;
                        checks.push(ConformanceCheck {
                            name: "lifecycle.hello",
                            status: "fail",
                            detail: format!("invalid PluginHelloRpcResult: {error}"),
                        });
                    }
                }
            }
        }
        Err(error) => {
            passed = false;
            checks.push(ConformanceCheck {
                name: "lifecycle.hello",
                status: "fail",
                detail: error,
            });
        }
    }

    // 3. Optional plugin.health
    match session.call(PLUGIN_HEALTH_METHOD, json!({}), timeout) {
        Ok(response) => {
            if let Some(error) = response.error {
                if is_unsupported_error_code(&error.code) {
                    checks.push(ConformanceCheck {
                        name: "lifecycle.health",
                        status: "skip",
                        detail: format!("not implemented ({})", error.code),
                    });
                } else {
                    passed = false;
                    checks.push(ConformanceCheck {
                        name: "lifecycle.health",
                        status: "fail",
                        detail: format!("error {}: {}", error.code, error.message),
                    });
                }
            } else if let Some(result) = response.result {
                match PluginHealthRpcResult::from_rpc_value(result) {
                    Ok(health) => checks.push(ConformanceCheck {
                        name: "lifecycle.health",
                        status: "pass",
                        detail: format!("status={:?}", health.status),
                    }),
                    Err(error) => {
                        passed = false;
                        checks.push(ConformanceCheck {
                            name: "lifecycle.health",
                            status: "fail",
                            detail: format!("invalid PluginHealthRpcResult: {error}"),
                        });
                    }
                }
            }
        }
        Err(error) => {
            passed = false;
            checks.push(ConformanceCheck {
                name: "lifecycle.health",
                status: "fail",
                detail: error,
            });
        }
    }

    // 4. Optional plugin.shutdown
    match session.shutdown() {
        Ok(true) => checks.push(ConformanceCheck {
            name: "lifecycle.shutdown",
            status: "pass",
            detail: "acknowledged graceful shutdown".to_owned(),
        }),
        Ok(false) => checks.push(ConformanceCheck {
            name: "lifecycle.shutdown",
            status: "skip",
            detail: "not implemented (v1 fallback to kill)".to_owned(),
        }),
        Err(error) => {
            passed = false;
            checks.push(ConformanceCheck {
                name: "lifecycle.shutdown",
                status: "fail",
                detail: error,
            });
        }
    }

    Ok(ConformanceReport {
        plugin_id: summary.plugin_id,
        passed,
        checks,
    })
}

fn resolve_plugin_dir(path: &Path) -> PathBuf {
    if path.file_name().and_then(|name| name.to_str()) == Some("manifest.json") {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    } else {
        path.to_path_buf()
    }
}

fn read_and_validate_manifest(manifest_path: &Path) -> Result<PluginManifest, String> {
    let meta = fs::metadata(manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    if meta.len() > MAX_PLUGIN_MANIFEST_BYTES {
        return Err("manifest.json exceeds 1 MiB limit".to_owned());
    }
    let bytes = fs::read(manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("manifest.json is not valid JSON: {error}"))?;
    PluginManifest::from_value(value)
        .map_err(|error| format!("manifest validation failed: {error}"))
}

fn parse_safe_relative_path(raw: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(format!("path '{raw}' must be a non-empty relative path"));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("unsafe path traversal in '{raw}'"));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(format!("path '{raw}' resolves to empty path"));
    }
    Ok(normalized)
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn read_bounded_line_sync<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, String> {
    line.clear();
    loop {
        let (chunk_len, found_newline) = {
            let available = reader
                .fill_buf()
                .map_err(|error| format!("stdout read failed: {error}"))?;
            if available.is_empty() {
                return Ok(line.len());
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let chunk_len = newline.map_or(available.len(), |idx| idx + 1);
            if line.len().saturating_add(chunk_len) > max_bytes {
                return Err(format!(
                    "plugin response line exceeded maximum allowed {} bytes",
                    max_bytes
                ));
            }
            line.extend_from_slice(&available[..chunk_len]);
            (chunk_len, newline.is_some())
        };
        reader.consume(chunk_len);
        if found_newline {
            return Ok(line.len());
        }
    }
}

fn is_unsupported_error_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_uppercase().as_str(),
        "METHOD_NOT_FOUND"
            | "UNKNOWN_METHOD"
            | "UNSUPPORTED_METHOD"
            | "PLUGIN_UNSUPPORTED_METHOD"
            | "NOT_IMPLEMENTED"
            | "UNSUPPORTED"
    )
}

pub fn default_timeout() -> Duration {
    Duration::from_millis(DEFAULT_TIMEOUT_MS)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::tempdir;

    use super::{default_timeout, dev_call, export_schemas, run_conformance, validate_plugin_path};

    #[cfg(unix)]
    fn write_sample_plugin(dir: &std::path::Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(dir.join("binaries")).expect("binaries dir");
        let bin = dir.join("binaries/plugin");
        fs::write(&bin, script).expect("write script");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("chmod");
        let manifest = json!({
            "formatVersion": 1,
            "id": "org.example.cli-demo",
            "name": "CLI Demo",
            "version": "0.1.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "danmaku",
            "category": "MEDIA",
            "capabilities": ["danmaku.match"],
            "configFields": [],
            "permissions": { "network": [], "filesystem": [] },
            "files": []
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).expect("manifest json"),
        )
        .expect("write manifest");
    }

    #[cfg(unix)]
    #[test]
    fn validate_dev_and_conformance_work_end_to_end() {
        let temp = tempdir().expect("tempdir");
        let plugin_dir = temp.path().join("plugin");
        write_sample_plugin(
            &plugin_dir,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               method=$(printf '%s' \"$line\" | sed -n 's/.*\"method\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               case \"$method\" in\n\
                 plugin.hello) printf '{\"id\":\"%s\",\"result\":{\"id\":\"org.example.cli-demo\",\"version\":\"0.1.0\",\"apiVersion\":1}}\\n' \"$id\" ;;\n\
                 plugin.health) printf '{\"id\":\"%s\",\"result\":{\"status\":\"ok\"}}\\n' \"$id\" ;;\n\
                 plugin.shutdown) printf '{\"id\":\"%s\",\"result\":{\"ok\":true}}\\n' \"$id\"; exit 0 ;;\n\
                 danmaku.match) printf '{\"id\":\"%s\",\"result\":{\"status\":\"NO_MATCH\"}}\\n' \"$id\" ;;\n\
                 *) printf '{\"id\":\"%s\",\"error\":{\"code\":\"METHOD_NOT_FOUND\",\"message\":\"unknown\"}}\\n' \"$id\" ;;\n\
               esac\n\
             done\n",
        );

        let summary = validate_plugin_path(&plugin_dir).expect("valid plugin");
        assert_eq!(summary.plugin_id, "org.example.cli-demo");

        let response = dev_call(
            &plugin_dir,
            "danmaku.match",
            json!({"fileName": "Demo.mkv"}),
            None,
            default_timeout(),
            false,
        )
        .expect("dev call succeeds");
        assert_eq!(
            response.result.as_ref().and_then(|v| v["status"].as_str()),
            Some("NO_MATCH")
        );

        let report = run_conformance(&plugin_dir, None, default_timeout()).expect("conformance");
        assert!(report.passed, "report failed: {report:?}");
        assert!(report.checks.iter().all(|check| check.status == "pass"));
    }

    #[test]
    fn schema_export_writes_valid_json_files() {
        let temp = tempdir().expect("tempdir");
        let paths = export_schemas(temp.path()).expect("export schemas");
        assert_eq!(paths.len(), 4);
        let manifest_v1: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths[0]).expect("read v1 manifest schema"))
                .expect("valid json");
        let rpc_v1: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths[1]).expect("read v1 rpc schema"))
                .expect("valid json");
        let manifest_v2: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths[2]).expect("read v2 manifest schema"))
                .expect("valid json");
        let rpc_v2: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths[3]).expect("read v2 rpc schema"))
                .expect("valid json");
        assert_eq!(manifest_v1["properties"]["apiVersion"]["const"], 1);
        assert!(rpc_v1["$defs"]["request"].is_object());
        assert_eq!(
            manifest_v2["properties"]["apiVersion"]["enum"],
            json!([2, 3])
        );
        assert!(rpc_v2["$defs"]["pluginToHostMethods"].is_object());
    }

    #[cfg(unix)]
    #[test]
    fn v2_dev_call_serves_mock_bidirectional_host_kv_and_catalog() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().expect("tempdir");
        let plugin_dir = temp.path().join("v2-plugin");
        fs::create_dir_all(plugin_dir.join("binaries")).expect("binaries dir");
        let bin = plugin_dir.join("binaries/plugin");
        let script = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    if "method" not in msg:
        continue
    req_id = msg["id"]
    method = msg["method"]
    if method == "plugin.hello":
        send({"id": req_id, "result": {"protocolVersion": 2, "supportsBidirectionalRpc": True}})
    elif method == "event.dispatch":
        send({"id": "h1", "method": "host.kv.set", "params": {"key": "lastEvent", "value": msg["params"]["eventId"]}})
        kv_set_resp = json.loads(sys.stdin.readline())
        send({"id": "h2", "method": "host.kv.get", "params": {"key": "lastEvent"}})
        kv_get_resp = json.loads(sys.stdin.readline())
        send({"id": req_id, "result": {"handled": True, "stored": kv_get_resp["result"]["value"], "bytes": kv_set_resp["result"]["bytes"]}})
    elif method == "plugin.shutdown":
        send({"id": req_id, "result": {"ok": True}})
        break
    else:
        send({"id": req_id, "error": {"code": "METHOD_NOT_FOUND", "message": "unknown"}})
"#;
        fs::write(&bin, script).expect("write script");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("chmod");
        let manifest = json!({
            "formatVersion": 1,
            "id": "org.example.v2-cli-demo",
            "name": "V2 CLI Demo",
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "general",
            "category": "AUTOMATION",
            "capabilities": ["events.subscribe"],
            "subscribedEvents": ["PLAYBACK_STOPPED"],
            "permissions": { "hostApi": ["kv.self"] }
        });
        fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).expect("manifest json"),
        )
        .expect("write manifest");

        let response = dev_call(
            &plugin_dir,
            "event.dispatch",
            json!({
                "eventId": "ev-42",
                "eventType": "PLAYBACK_STOPPED",
                "occurredAt": 1700000000,
                "payload": { "itemId": "item-1" }
            }),
            None,
            default_timeout(),
            false,
        )
        .expect("v2 dev call succeeds");
        assert!(response.error.is_none());
        assert_eq!(
            response.result.as_ref().and_then(|v| v["stored"].as_str()),
            Some("ev-42")
        );
    }

    #[cfg(unix)]
    #[test]
    fn init_generates_valid_projects_for_all_languages_and_runnable_python_scaffolds() {
        use crate::scaffold::{InitOptions, ScaffoldLang, ScaffoldTemplate, init_plugin_project};
        use lux_plugin_protocol::PluginManifest;
        use serde_json::Value;

        let root = tempdir().expect("tempdir");
        for template in [
            ScaffoldTemplate::General,
            ScaffoldTemplate::Subtitle,
            ScaffoldTemplate::Danmaku,
            ScaffoldTemplate::Metadata,
        ] {
            for lang in [ScaffoldLang::Python, ScaffoldLang::Rust, ScaffoldLang::Go] {
                let out_dir = root
                    .path()
                    .join(format!("{}-{}", lang.as_str(), template.as_str()));
                let plugin_id = format!("org.example.{}.{}", lang.as_str(), template.as_str());
                let result = init_plugin_project(&InitOptions {
                    lang,
                    template,
                    plugin_id: plugin_id.clone(),
                    name: format!("Test {} {}", lang.as_str(), template.as_str()),
                    out_dir: out_dir.clone(),
                })
                .expect("init succeeds");
                assert!(result.written_files.len() >= 4);

                let manifest_raw =
                    fs::read(out_dir.join("manifest.json")).expect("manifest exists");
                let manifest_val: Value =
                    serde_json::from_slice(&manifest_raw).expect("valid manifest json");
                let manifest =
                    PluginManifest::from_value(manifest_val).expect("manifest validates");
                assert_eq!(manifest.id, plugin_id);

                if lang == ScaffoldLang::Python {
                    let summary =
                        validate_plugin_path(&out_dir).expect("python scaffold validates");
                    assert_eq!(summary.plugin_id, plugin_id);
                    let report = run_conformance(&out_dir, None, default_timeout())
                        .expect("python scaffold passes conformance");
                    assert!(report.passed, "conformance failed: {:?}", report.checks);

                    if template == ScaffoldTemplate::Danmaku {
                        use lux_plugin_protocol::{
                            DanmakuFetchResult, DanmakuMatchRpcResult, DanmakuMatchStatus,
                        };
                        let match_resp = dev_call(
                            &out_dir,
                            "danmaku.match",
                            json!({"fileName": "Demo.mkv"}),
                            None,
                            default_timeout(),
                            false,
                        )
                        .expect("danmaku.match succeeds");
                        let parsed_match: DanmakuMatchRpcResult =
                            serde_json::from_value(match_resp.result.expect("match result"))
                                .expect("danmaku.match matches protocol");
                        assert_eq!(parsed_match.status, DanmakuMatchStatus::NoMatch);

                        let fetch_resp = dev_call(
                            &out_dir,
                            "danmaku.fetch",
                            json!({"episodeId": "ep-1"}),
                            None,
                            default_timeout(),
                            false,
                        )
                        .expect("danmaku.fetch succeeds");
                        let parsed_fetch: DanmakuFetchResult =
                            serde_json::from_value(fetch_resp.result.expect("fetch result"))
                                .expect("danmaku.fetch matches protocol");
                        assert!(!parsed_fetch.xml_base64.is_empty());
                    }
                } else if lang == ScaffoldLang::Rust {
                    let main_rs =
                        fs::read_to_string(out_dir.join("src/main.rs")).expect("rust main.rs");
                    assert!(
                        !main_rs.contains("=> json!("),
                        "Rust scaffold arms must return (Value, bool) tuples: {main_rs}"
                    );
                    if template == ScaffoldTemplate::Danmaku {
                        assert!(main_rs.contains("\"NO_MATCH\""));
                        assert!(main_rs.contains("\"xmlBase64\""));
                    }
                } else if lang == ScaffoldLang::Go && template == ScaffoldTemplate::Danmaku {
                    let main_go =
                        fs::read_to_string(out_dir.join("cmd/plugin/main.go")).expect("go main.go");
                    assert!(main_go.contains("\"NO_MATCH\""));
                    assert!(main_go.contains("\"xmlBase64\""));
                }
            }
        }
    }

    #[test]
    fn validate_plugin_zip_rejects_duplicate_entries_and_oversized_decompression() {
        use std::io::Write as _;
        use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

        let sample_manifest = serde_json::to_vec(&json!({
            "formatVersion": 1,
            "id": "org.example.zip-check",
            "name": "Zip Check",
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["events.subscribe"],
            "subscribedEvents": ["MEDIA_ADDED"],
            "files": []
        }))
        .expect("manifest bytes");

        let temp = tempdir().expect("tempdir");
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        // 1. Duplicate normalized regular entry must be rejected.
        let dup_entry_zip = temp.path().join("dup-entry.zip");
        {
            let mut writer = ZipWriter::new(fs::File::create(&dup_entry_zip).expect("create zip"));
            writer
                .start_file("manifest.json", opts)
                .expect("start manifest");
            writer.write_all(&sample_manifest).expect("write manifest");
            writer
                .start_file("binaries/plugin", opts)
                .expect("start bin 1");
            writer.write_all(b"#!/bin/sh\n").expect("write bin 1");
            writer
                .start_file("./binaries/plugin", opts)
                .expect("start bin 2");
            writer.write_all(b"#!/bin/sh\nevil\n").expect("write bin 2");
            writer.finish().expect("finish zip");
        }
        let dup_err = validate_plugin_path(&dup_entry_zip).expect_err("duplicate entry must fail");
        assert!(dup_err.contains("duplicate entry"), "{dup_err}");

        // 2. Duplicate manifest.json must be rejected.
        let dup_manifest_zip = temp.path().join("dup-manifest.zip");
        {
            let mut writer =
                ZipWriter::new(fs::File::create(&dup_manifest_zip).expect("create zip"));
            writer
                .start_file("manifest.json", opts)
                .expect("start manifest 1");
            writer
                .write_all(&sample_manifest)
                .expect("write manifest 1");
            writer
                .start_file("./manifest.json", opts)
                .expect("start manifest 2");
            writer
                .write_all(&sample_manifest)
                .expect("write manifest 2");
            writer
                .start_file("binaries/plugin", opts)
                .expect("start bin");
            writer.write_all(b"#!/bin/sh\n").expect("write bin");
            writer.finish().expect("finish zip");
        }
        let dup_manifest_err =
            validate_plugin_path(&dup_manifest_zip).expect_err("duplicate manifest must fail");
        assert!(
            dup_manifest_err.contains("duplicate entry 'manifest.json'"),
            "{dup_manifest_err}"
        );

        // 3. Oversized uncompressed payload is rejected against configured byte limit.
        let big_payload_zip = temp.path().join("big-payload.zip");
        {
            let mut writer =
                ZipWriter::new(fs::File::create(&big_payload_zip).expect("create zip"));
            writer
                .start_file("manifest.json", opts)
                .expect("start manifest");
            writer.write_all(&sample_manifest).expect("write manifest");
            writer
                .start_file("binaries/plugin", opts)
                .expect("start bin");
            writer.write_all(&[b'A'; 4096]).expect("write payload");
            writer.finish().expect("finish zip");
        }
        let size_err = super::validate_plugin_zip_with_limits(&big_payload_zip, 4096, 2048)
            .expect_err("uncompressed limit exceeded must fail");
        assert!(size_err.contains("uncompressed size exceeds"), "{size_err}");

        let manifest_err = super::validate_plugin_zip_with_limits(&big_payload_zip, 64, 65536)
            .expect_err("manifest limit exceeded must fail");
        assert!(
            manifest_err.contains("manifest.json exceeds"),
            "{manifest_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn v2_mock_host_strm_and_metadata_responses_match_protocol_dtos() {
        use std::os::unix::fs::PermissionsExt;

        use lux_plugin_protocol::{
            HostMetadataSearchResult, HostStrmDeleteResult, HostStrmTriggerScanResult,
            HostStrmUpsertResult,
        };

        let temp = tempdir().expect("tempdir");
        let plugin_dir = temp.path().join("v2-strm-mock");
        fs::create_dir_all(plugin_dir.join("binaries")).expect("binaries dir");
        let bin = plugin_dir.join("binaries/plugin");
        let script = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    if "method" not in msg:
        continue
    req_id = msg["id"]
    method = msg["method"]
    if method == "plugin.hello":
        send({"id": req_id, "result": {"protocolVersion": 2, "supportsBidirectionalRpc": True}})
    elif method == "task.run":
        send({"id": "h1", "method": "host.strm.upsert", "params": {"libraryId": "lib-9", "relativePath": "Film/A.strm", "content": "lux-plugin://org.example.mock/1"}})
        upsert = json.loads(sys.stdin.readline())["result"]
        send({"id": "h2", "method": "host.strm.delete", "params": {"libraryId": "lib-9", "relativePath": "Film/A.strm"}})
        deleted = json.loads(sys.stdin.readline())["result"]
        send({"id": "h3", "method": "host.strm.triggerScan", "params": {"libraryId": "lib-9", "paths": ["Film/A.strm", "Film/B.strm"], "deletedPaths": ["Film/C.strm"]}})
        scan = json.loads(sys.stdin.readline())["result"]
        send({"id": "h4", "method": "host.metadata.search", "params": {"query": "Matrix", "itemType": "MOVIE"}})
        meta = json.loads(sys.stdin.readline())["result"]
        send({"id": req_id, "result": {"upsert": upsert, "deleted": deleted, "scan": scan, "meta": meta}})
    elif method == "plugin.shutdown":
        send({"id": req_id, "result": {"ok": True}})
        break
    else:
        send({"id": req_id, "error": {"code": "METHOD_NOT_FOUND", "message": "unknown"}})
"#;
        fs::write(&bin, script).expect("write script");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("chmod");
        let manifest = json!({
            "formatVersion": 1,
            "id": "org.example.v2-strm-mock",
            "name": "V2 STRM Mock",
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "general",
            "category": "AUTOMATION",
            "capabilities": ["tasks.run"],
            "scheduledTasks": [{
                "taskType": "PLUGIN_TASK:sync",
                "ownerType": "GLOBAL",
                "name": "Sync",
                "description": "Sync task",
                "defaultSchedule": "0 */6 * * *"
            }],
            "permissions": { "hostApi": ["strm.write", "metadata.read"] }
        });
        fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).expect("manifest json"),
        )
        .expect("write manifest");

        let response = dev_call(
            &plugin_dir,
            "task.run",
            json!({ "runId": "r1", "taskType": "PLUGIN_TASK:sync" }),
            None,
            default_timeout(),
            false,
        )
        .expect("task.run succeeds");
        let result = response.result.expect("result present");
        let upsert: HostStrmUpsertResult =
            serde_json::from_value(result["upsert"].clone()).expect("HostStrmUpsertResult");
        assert_eq!(upsert.library_id, "lib-9");
        assert_eq!(upsert.relative_path, "Film/A.strm");
        assert_eq!(upsert.bytes, "lux-plugin://org.example.mock/1".len() + 1);

        let deleted: HostStrmDeleteResult =
            serde_json::from_value(result["deleted"].clone()).expect("HostStrmDeleteResult");
        assert!(deleted.deleted);
        assert_eq!(deleted.library_id, "lib-9");
        assert_eq!(deleted.relative_path, "Film/A.strm");

        let scan: HostStrmTriggerScanResult =
            serde_json::from_value(result["scan"].clone()).expect("HostStrmTriggerScanResult");
        assert_eq!(scan.library_id, "lib-9");
        assert_eq!(scan.queued_paths, 3);
        assert_eq!(scan.job_id.as_deref(), Some("job-mock-1"));

        let meta: HostMetadataSearchResult =
            serde_json::from_value(result["meta"].clone()).expect("HostMetadataSearchResult");
        assert_eq!(meta.provider_key, "tmdb");
        assert!(meta.items.is_empty());
    }
}
