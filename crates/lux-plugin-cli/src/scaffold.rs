//! Project scaffolding for `lux-plugin init`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaffoldLang {
    Rust,
    Python,
    Go,
}

impl ScaffoldLang {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Ok(Self::Rust),
            "python" | "py" => Ok(Self::Python),
            "go" | "golang" => Ok(Self::Go),
            other => Err(format!(
                "unsupported --lang '{other}' (expected rust, python, or go)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Go => "go",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaffoldTemplate {
    General,
    Danmaku,
    Metadata,
    Subtitle,
}

impl ScaffoldTemplate {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "general" => Ok(Self::General),
            "danmaku" => Ok(Self::Danmaku),
            "metadata" => Ok(Self::Metadata),
            "subtitle" => Ok(Self::Subtitle),
            other => Err(format!(
                "unsupported --template '{other}' (expected general, danmaku, metadata, or subtitle)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Danmaku => "danmaku",
            Self::Metadata => "metadata",
            Self::Subtitle => "subtitle",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InitOptions {
    pub lang: ScaffoldLang,
    pub template: ScaffoldTemplate,
    pub plugin_id: String,
    pub name: String,
    pub out_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct InitResult {
    pub out_dir: PathBuf,
    pub written_files: Vec<PathBuf>,
}

pub fn init_plugin_project(options: &InitOptions) -> Result<InitResult, String> {
    if options.plugin_id.trim().is_empty() || options.plugin_id.len() > 128 {
        return Err("plugin id must be 1..=128 characters".to_owned());
    }
    if options.name.trim().is_empty() || options.name.len() > 256 {
        return Err("plugin name must be 1..=256 characters".to_owned());
    }
    fs::create_dir_all(&options.out_dir)
        .map_err(|error| format!("cannot create {}: {error}", options.out_dir.display()))?;

    let mut written_files = Vec::new();

    let manifest = build_manifest(options);
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| format!("failed to serialize manifest.json: {error}"))?;
    write_file(
        &options.out_dir.join("manifest.json"),
        &manifest_bytes,
        false,
        &mut written_files,
    )?;

    match options.lang {
        ScaffoldLang::Python => {
            let script = build_python_entrypoint(options);
            write_file(
                &options.out_dir.join("binaries/plugin"),
                script.as_bytes(),
                true,
                &mut written_files,
            )?;
        }
        ScaffoldLang::Rust => {
            write_file(
                &options.out_dir.join("Cargo.toml"),
                build_rust_cargo_toml(options).as_bytes(),
                false,
                &mut written_files,
            )?;
            write_file(
                &options.out_dir.join("src/main.rs"),
                build_rust_main(options).as_bytes(),
                false,
                &mut written_files,
            )?;
        }
        ScaffoldLang::Go => {
            write_file(
                &options.out_dir.join("go.mod"),
                build_go_mod(options).as_bytes(),
                false,
                &mut written_files,
            )?;
            write_file(
                &options.out_dir.join("cmd/plugin/main.go"),
                build_go_main(options).as_bytes(),
                false,
                &mut written_files,
            )?;
        }
    }

    write_file(
        &options.out_dir.join(".github/workflows/release.yml"),
        build_release_workflow(options).as_bytes(),
        false,
        &mut written_files,
    )?;

    write_file(
        &options.out_dir.join("README.md"),
        build_readme(options).as_bytes(),
        false,
        &mut written_files,
    )?;

    Ok(InitResult {
        out_dir: options.out_dir.clone(),
        written_files,
    })
}

fn write_file(
    path: &Path,
    bytes: &[u8],
    executable: bool,
    written: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    fs::write(path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    written.push(path.to_path_buf());
    Ok(())
}

fn build_manifest(options: &InitOptions) -> Value {
    let base_desc = format!(
        "Lux {} plugin generated with lux-plugin init ({})",
        options.template.as_str(),
        options.lang.as_str()
    );
    match options.template {
        ScaffoldTemplate::General => json!({
            "formatVersion": 1,
            "id": options.plugin_id,
            "name": options.name,
            "description": base_desc,
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "general",
            "category": "AUTOMATION",
            "capabilities": ["events.subscribe", "tasks.run"],
            "subscribedEvents": ["PLAYBACK_STOPPED", "MEDIA_ADDED"],
            "configFields": [
                {
                    "key": "endpoint",
                    "label": "API Endpoint",
                    "type": "text",
                    "required": false,
                    "defaultValue": "https://api.example.com"
                }
            ],
            "scheduledTasks": [
                {
                    "taskType": "PLUGIN_TASK:sync",
                    "ownerType": "GLOBAL",
                    "name": "Sync Task",
                    "description": "Periodic synchronization job",
                    "defaultSchedule": "0 */6 * * *"
                }
            ],
            "permissions": {
                "network": ["api.example.com"],
                "hostApi": ["kv.self", "catalog.read", "task.progress"]
            },
            "files": []
        }),
        ScaffoldTemplate::Subtitle => json!({
            "formatVersion": 1,
            "id": options.plugin_id,
            "name": options.name,
            "description": base_desc,
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "subtitle",
            "category": "MEDIA",
            "capabilities": ["subtitle.search", "subtitle.download"],
            "configFields": [
                {
                    "key": "apiKey",
                    "label": "API Key",
                    "type": "password",
                    "required": false,
                    "sensitive": true
                }
            ],
            "permissions": {
                "network": ["api.example.com"],
                "hostApi": ["kv.self", "sidecar.subtitle.write"]
            },
            "files": []
        }),
        ScaffoldTemplate::Danmaku => json!({
            "formatVersion": 1,
            "id": options.plugin_id,
            "name": options.name,
            "description": base_desc,
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "danmaku",
            "category": "MEDIA",
            "capabilities": ["danmaku.match", "danmaku.search", "danmaku.fetch"],
            "configFields": [
                {
                    "key": "apiBaseUrl",
                    "label": "Danmaku API Base URL",
                    "type": "text",
                    "required": false,
                    "defaultValue": "https://danmaku.example.com"
                }
            ],
            "permissions": {
                "network": ["danmaku.example.com"],
                "hostApi": ["kv.self"]
            },
            "files": []
        }),
        ScaffoldTemplate::Metadata => json!({
            "formatVersion": 1,
            "id": options.plugin_id,
            "name": options.name,
            "description": base_desc,
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
            "type": "metadata",
            "category": "SCRAPER",
            "providerKey": options.plugin_id.rsplit('.').next().unwrap_or("example"),
            "supportedItemTypes": ["Movie", "Series"],
            "capabilities": ["metadata.search", "metadata.get"],
            "configFields": [
                {
                    "key": "apiKey",
                    "label": "Provider API Key",
                    "type": "password",
                    "required": false,
                    "sensitive": true
                }
            ],
            "permissions": {
                "network": ["api.example.com"],
                "hostApi": ["kv.self"]
            },
            "files": []
        }),
    }
}

fn build_python_entrypoint(options: &InitOptions) -> String {
    let handler_branch = match options.template {
        ScaffoldTemplate::General => {
            r#"    elif method == "event.dispatch":
        call_host("host.kv.set", {"key": "last-event", "value": params})
        send({"id": req_id, "result": {"handled": True}})
    elif method == "task.run":
        run_id = params.get("runId", "")
        call_host("host.task.reportProgress", {"runId": run_id, "progress": 100, "message": "done"})
        send({"id": req_id, "result": {"status": "COMPLETED", "processed": 1}})"#
        }
        ScaffoldTemplate::Subtitle => {
            r#"    elif method == "subtitle.search":
        send({
            "id": req_id,
            "result": {
                "candidates": [{
                    "id": "sub-1",
                    "title": f"{params.get('title', 'Sample')} (zh-CN)",
                    "language": "zh-CN",
                    "format": "srt",
                    "hearingImpaired": False,
                    "forced": False
                }]
            }
        })
    elif method == "subtitle.download":
        send({
            "id": req_id,
            "result": {
                "format": "srt",
                "language": params.get("language") or "zh-CN",
                "content": "1\n00:00:01,000 --> 00:00:03,000\nHello from Lux subtitle plugin\n",
                "forced": False,
                "hearingImpaired": False
            }
        })"#
        }
        ScaffoldTemplate::Danmaku => {
            r#"    elif method == "danmaku.match":
        send({"id": req_id, "result": {"status": "NO_MATCH"}})
    elif method == "danmaku.search":
        send({"id": req_id, "result": {"candidates": []}})
    elif method == "danmaku.fetch":
        send({"id": req_id, "result": {"xmlBase64": "PGk+PGQgcD0iMS4wLDEsMjUsMTY3NzcyMTUsMTcwMDAwMDAwMCwwLDAsMSI+aGVsbG88L2Q+PC9pPg=="}})"#
        }
        ScaffoldTemplate::Metadata => {
            r#"    elif method == "metadata.search":
        send({"id": req_id, "result": {"items": []}})
    elif method == "metadata.get":
        send({"id": req_id, "result": {"item": None}})"#
        }
    };

    format!(
        r#"#!/usr/bin/env python3
from collections import deque
import json
import os
import sys

PLUGIN_ID = {plugin_id:?}
PLUGIN_NAME = {plugin_name:?}
next_host_id = 1
pending_requests = deque()

def log(message):
    sys.stderr.write(f"[{{PLUGIN_ID}}] {{message}}\n")
    sys.stderr.flush()

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def call_host(method, params):
    global next_host_id
    req_id = f"host-{{next_host_id}}"
    next_host_id += 1
    send({{"id": req_id, "method": method, "params": params}})
    while True:
        raw = sys.stdin.readline()
        if not raw:
            raise RuntimeError("EOF waiting for host response")
        if not raw.strip():
            continue
        msg = json.loads(raw)
        if msg.get("id") == req_id and "method" not in msg:
            return msg
        if "method" in msg:
            pending_requests.append(msg)

def next_request():
    if pending_requests:
        return pending_requests.popleft()
    while True:
        raw = sys.stdin.readline()
        if not raw:
            return None
        if not raw.strip():
            continue
        msg = json.loads(raw)
        if "method" in msg:
            return msg

def load_config():
    path = os.environ.get("LUX_PLUGIN_CONFIG_PATH")
    if not path or not os.path.exists(path):
        return {{}}
    with open(path, "r", encoding="utf-8") as fh:
        return json.load(fh)

config = load_config()

while True:
    msg = next_request()
    if msg is None:
        break
    req_id = msg["id"]
    method = msg["method"]
    params = msg.get("params") or {{}}

    if method == "plugin.hello":
        send({{
            "id": req_id,
            "result": {{
                "id": PLUGIN_ID,
                "name": PLUGIN_NAME,
                "version": "0.1.0",
                "apiVersion": 2,
                "protocolVersion": 2,
                "maxInflight": 8,
                "supportsBidirectionalRpc": True,
                "supportsConfigReload": True
            }}
        }})
    elif method == "plugin.health":
        send({{"id": req_id, "result": {{"status": "ok", "message": "ready"}}}})
    elif method == "plugin.config_changed":
        config = load_config()
        log("reloaded configuration")
        send({{"id": req_id, "result": {{"reloaded": True}}}})
    elif method == "plugin.shutdown":
        send({{"id": req_id, "result": {{"ok": True}}}})
        break
{handler_branch}
    else:
        send({{"id": req_id, "error": {{"code": "METHOD_NOT_FOUND", "message": f"unsupported method: {{method}}"}}}})
"#,
        plugin_id = options.plugin_id,
        plugin_name = options.name,
        handler_branch = handler_branch,
    )
}

fn build_rust_cargo_toml(options: &InitOptions) -> String {
    let pkg_name = options
        .plugin_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    format!(
        r#"[package]
name = "{pkg_name}"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "plugin"
path = "src/main.rs"

[dependencies]
serde = {{ version = "1", features = ["derive"] }}
serde_json = "1"
"#
    )
}

fn build_rust_main(options: &InitOptions) -> String {
    let custom_arm = match options.template {
        ScaffoldTemplate::General => {
            r#"            "event.dispatch" => (
                json!({ "id": id, "result": { "handled": true } }),
                false,
            ),
            "task.run" => (
                json!({ "id": id, "result": { "status": "COMPLETED", "processed": 0 } }),
                false,
            ),"#
        }
        ScaffoldTemplate::Subtitle => {
            r#"            "subtitle.search" => (
                json!({ "id": id, "result": { "candidates": [] } }),
                false,
            ),
            "subtitle.download" => (
                json!({
                    "id": id,
                    "result": {
                        "format": "srt",
                        "language": "zh-CN",
                        "content": "1\n00:00:01,000 --> 00:00:03,000\nHello from Lux subtitle plugin\n",
                        "forced": false,
                        "hearingImpaired": false
                    }
                }),
                false,
            ),"#
        }
        ScaffoldTemplate::Danmaku => {
            r#"            "danmaku.match" => (
                json!({ "id": id, "result": { "status": "NO_MATCH" } }),
                false,
            ),
            "danmaku.search" => (
                json!({ "id": id, "result": { "candidates": [] } }),
                false,
            ),
            "danmaku.fetch" => (
                json!({
                    "id": id,
                    "result": {
                        "xmlBase64": "PGk+PGQgcD0iMS4wLDEsMjUsMTY3NzcyMTUsMTcwMDAwMDAwMCwwLDAsMSI+aGVsbG88L2Q+PC9pPg=="
                    }
                }),
                false,
            ),"#
        }
        ScaffoldTemplate::Metadata => {
            r#"            "metadata.search" => (
                json!({ "id": id, "result": { "items": [] } }),
                false,
            ),
            "metadata.get" => (
                json!({ "id": id, "result": { "item": null } }),
                false,
            ),"#
        }
    };

    format!(
        r#"use std::io::{{self, BufRead, Write}};

use serde_json::{{Value, json}};

const PLUGIN_ID: &str = {plugin_id:?};
const PLUGIN_NAME: &str = {plugin_name:?};

fn main() {{
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line in stdin.lock().lines() {{
        let Ok(raw) = line else {{ break }};
        if raw.trim().is_empty() {{
            continue;
        }}
        let Ok(msg) = serde_json::from_str::<Value>(&raw) else {{
            eprintln!("[{{PLUGIN_ID}}] ignored invalid JSON frame");
            continue;
        }};
        let Some(method) = msg.get("method").and_then(Value::as_str) else {{
            continue;
        }};
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        let (reply, should_exit) = match method {{
            "plugin.hello" => (
                json!({{
                    "id": id,
                    "result": {{
                        "id": PLUGIN_ID,
                        "name": PLUGIN_NAME,
                        "version": env!("CARGO_PKG_VERSION"),
                        "apiVersion": 2,
                        "protocolVersion": 2,
                        "maxInflight": 8,
                        "supportsBidirectionalRpc": true,
                        "supportsConfigReload": true
                    }}
                }}),
                false,
            ),
            "plugin.health" => (
                json!({{ "id": id, "result": {{ "status": "ok", "message": "ready" }} }}),
                false,
            ),
            "plugin.config_changed" => (
                json!({{ "id": id, "result": {{ "reloaded": true }} }}),
                false,
            ),
            "plugin.shutdown" => (
                json!({{ "id": id, "result": {{ "ok": true }} }}),
                true,
            ),
{custom_arm}
            other => (
                json!({{
                    "id": id,
                    "error": {{
                        "code": "METHOD_NOT_FOUND",
                        "message": format!("unsupported method: {{other}}")
                    }}
                }}),
                false,
            ),
        }};

        let _ = writeln!(stdout, "{{reply}}");
        let _ = stdout.flush();
        if should_exit {{
            break;
        }}
    }}
}}
"#,
        plugin_id = options.plugin_id,
        plugin_name = options.name,
        custom_arm = custom_arm,
    )
}

fn build_go_mod(options: &InitOptions) -> String {
    let module = options.plugin_id.replace('.', "/");
    format!("module example.com/{module}\n\ngo 1.22\n")
}

fn build_go_main(options: &InitOptions) -> String {
    let custom_cases = match options.template {
        ScaffoldTemplate::General => {
            r#"	case "event.dispatch":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"handled": true}})
	case "task.run":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"status": "COMPLETED", "processed": 0}})"#
        }
        ScaffoldTemplate::Subtitle => {
            r#"	case "subtitle.search":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"candidates": []any{}}})
	case "subtitle.download":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{
			"format": "srt", "language": "zh-CN", "content": "1\n00:00:01,000 --> 00:00:03,000\nHello\n",
		}})"#
        }
        ScaffoldTemplate::Danmaku => {
            r#"	case "danmaku.match":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"status": "NO_MATCH"}})
	case "danmaku.search":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"candidates": []any{}}})
	case "danmaku.fetch":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"xmlBase64": "PGk+PGQgcD0iMS4wLDEsMjUsMTY3NzcyMTUsMTcwMDAwMDAwMCwwLDAsMSI+aGVsbG88L2Q+PC9pPg=="}})"#
        }
        ScaffoldTemplate::Metadata => {
            r#"	case "metadata.search":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"items": []any{}}})
	case "metadata.get":
		writeJSON(map[string]any{"id": req.ID, "result": map[string]any{"item": nil}})"#
        }
    };

    format!(
        r#"package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
)

const (
	pluginID   = {plugin_id:?}
	pluginName = {plugin_name:?}
)

type rpcFrame struct {{
	ID     string          `json:"id"`
	Method string          `json:"method"`
	Params json.RawMessage `json:"params"`
}}

func writeJSON(v any) {{
	raw, err := json.Marshal(v)
	if err != nil {{
		fmt.Fprintf(os.Stderr, "[%s] marshal error: %v\n", pluginID, err)
		return
	}}
	fmt.Println(string(raw))
}}

func main() {{
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64*1024), 4*1024*1024)
	for scanner.Scan() {{
		line := scanner.Bytes()
		if len(line) == 0 {{
			continue
		}}
		var req rpcFrame
		if err := json.Unmarshal(line, &req); err != nil || req.Method == "" {{
			continue
		}}
		switch req.Method {{
		case "plugin.hello":
			writeJSON(map[string]any{{
				"id": req.ID,
				"result": map[string]any{{
					"id":                       pluginID,
					"name":                     pluginName,
					"version":                  "0.1.0",
					"apiVersion":               2,
					"protocolVersion":          2,
					"maxInflight":              8,
					"supportsBidirectionalRpc": true,
					"supportsConfigReload":     true,
				}},
			}})
		case "plugin.health":
			writeJSON(map[string]any{{"id": req.ID, "result": map[string]any{{"status": "ok", "message": "ready"}}}})
		case "plugin.config_changed":
			writeJSON(map[string]any{{"id": req.ID, "result": map[string]any{{"reloaded": true}}}})
		case "plugin.shutdown":
			writeJSON(map[string]any{{"id": req.ID, "result": map[string]any{{"ok": true}}}})
			return
{custom_cases}
		default:
			writeJSON(map[string]any{{
				"id": req.ID,
				"error": map[string]any{{
					"code":    "METHOD_NOT_FOUND",
					"message": "unsupported method: " + req.Method,
				}},
			}})
		}}
	}}
}}
"#,
        plugin_id = options.plugin_id,
        plugin_name = options.name,
        custom_cases = custom_cases,
    )
}

fn build_release_workflow(options: &InitOptions) -> String {
    let build_step = match options.lang {
        ScaffoldLang::Python => {
            r#"      - name: Package Python entrypoint
        run: |
          mkdir -p dist/pkg/binaries
          cp manifest.json dist/pkg/manifest.json
          cp binaries/plugin dist/pkg/binaries/plugin
          chmod +x dist/pkg/binaries/plugin"#
        }
        ScaffoldLang::Rust => {
            r#"      - name: Build Rust binary
        run: |
          cargo build --release --target ${{ matrix.rust_target }}
          mkdir -p dist/pkg/binaries
          cp manifest.json dist/pkg/manifest.json
          cp target/${{ matrix.rust_target }}/release/plugin dist/pkg/binaries/plugin"#
        }
        ScaffoldLang::Go => {
            r#"      - name: Build Go binary
        run: |
          CGO_ENABLED=0 GOOS=linux GOARCH=${{ matrix.goarch }} go build -o dist/pkg/binaries/plugin ./cmd/plugin
          cp manifest.json dist/pkg/manifest.json"#
        }
    };

    format!(
        r#"name: Release Lux Plugin ({plugin_id})

on:
  push:
    tags:
      - "v*"

jobs:
  package:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        include:
          - platform: linux-x86_64
            rust_target: x86_64-unknown-linux-gnu
            goarch: amd64
          - platform: linux-aarch64
            rust_target: aarch64-unknown-linux-gnu
            goarch: arm64
    steps:
      - uses: actions/checkout@v4
{build_step}
      - name: Zip & checksum
        run: |
          (cd dist/pkg && zip -r "../{plugin_id}-${{{{ github.ref_name }}}}-${{{{ matrix.platform }}}}.zip" .)
          sha256sum "dist/{plugin_id}-${{{{ github.ref_name }}}}-${{{{ matrix.platform }}}}.zip" > "dist/{plugin_id}-${{{{ github.ref_name }}}}-${{{{ matrix.platform }}}}.zip.sha256"
"#,
        plugin_id = options.plugin_id,
        build_step = build_step,
    )
}

fn build_readme(options: &InitOptions) -> String {
    let build_hint = match options.lang {
        ScaffoldLang::Python => "Python 3 entrypoint is ready to run at `binaries/plugin`.",
        ScaffoldLang::Rust => {
            "Build the executable before running `lux-plugin dev` / `conformance`:\n\n```bash\ncargo build --release\nmkdir -p binaries && cp target/release/plugin binaries/plugin\n```"
        }
        ScaffoldLang::Go => {
            "Build the executable before running `lux-plugin dev` / `conformance`:\n\n```bash\nmkdir -p binaries && go build -o binaries/plugin ./cmd/plugin\n```"
        }
    };
    format!(
        r#"# {name} (`{id}`)

Generated by `lux-plugin init --lang {lang} --template {template}`.

## Quickstart

{build_hint}

```bash
# 1. Offline manifest & package validation
lux-plugin validate .

# 2. Protocol conformance test (hello / health / shutdown / unknown method)
lux-plugin conformance .

# 3. Local mock-host RPC call (supports bidirectional Host API mocks)
lux-plugin dev . --method plugin.health
```

## Publishing to a Self-Hosted Plugin Store

See `docs/PLUGIN-STORE-PUBLISHING.md` in the Lux repository for packaging ZIPs,
generating `sha256` digests, and publishing `index.json`.
"#,
        name = options.name,
        id = options.plugin_id,
        lang = options.lang.as_str(),
        template = options.template.as_str(),
        build_hint = build_hint,
    )
}
