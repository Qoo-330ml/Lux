use std::{env, path::PathBuf, process::ExitCode, time::Duration};

use lux_plugin_cli::{
    default_timeout, dev_call, export_schemas, run_conformance, validate_plugin_path,
};
use lux_plugin_protocol::schema::{
    manifest_v1_schema, manifest_v2_schema, rpc_v1_schema, rpc_v2_schema,
};
use serde_json::{Value, json};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let result = match args[0].as_str() {
        "validate" => cmd_validate(&args[1..]),
        "schema" => cmd_schema(&args[1..]),
        "dev" => cmd_dev(&args[1..]),
        "conformance" => cmd_conformance(&args[1..]),
        other => Err(format!("unknown subcommand '{other}' (run with --help)")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_validate(args: &[String]) -> Result<(), String> {
    let mut target: Option<PathBuf> = None;
    let mut as_json = false;
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag '{arg}' for validate"));
        } else if target.is_none() {
            target = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected positional argument '{arg}'"));
        }
    }
    let target = target
        .ok_or_else(|| "usage: lux-plugin validate <dir|manifest.json|zip> [--json]".to_owned())?;
    let summary = validate_plugin_path(&target)?;
    if as_json {
        let payload = json!({
            "ok": true,
            "pluginId": summary.plugin_id,
            "version": summary.version,
            "type": summary.plugin_type,
            "apiVersion": summary.api_version,
            "capabilities": summary.capabilities,
            "entrypoint": summary.entrypoint,
            "checkedFiles": summary.checked_files,
            "warnings": summary.warnings,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("serialize summary")
        );
    } else {
        println!(
            "OK: {} v{} (type={}, apiVersion={}, entrypoint={}, verifiedFiles={})",
            summary.plugin_id,
            summary.version,
            summary.plugin_type,
            summary.api_version,
            summary.entrypoint,
            summary.checked_files
        );
        for warning in &summary.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(())
}

fn cmd_schema(args: &[String]) -> Result<(), String> {
    let mut out_dir: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--out-dir" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--out-dir requires a directory path".to_owned())?;
                out_dir = Some(PathBuf::from(value));
                index += 2;
            }
            other => return Err(format!("unknown argument '{other}' for schema")),
        }
    }

    if let Some(dir) = out_dir {
        for path in export_schemas(&dir)? {
            println!("wrote {}", path.display());
        }
    } else {
        let combined = json!({
            "v1": {
                "manifest": manifest_v1_schema(),
                "rpc": rpc_v1_schema(),
            },
            "v2": {
                "manifest": manifest_v2_schema(),
                "rpc": rpc_v2_schema(),
            },
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&combined).expect("serialize schemas")
        );
    }
    Ok(())
}

fn cmd_dev(args: &[String]) -> Result<(), String> {
    let mut target: Option<PathBuf> = None;
    let mut method: Option<String> = None;
    let mut params_raw: Option<String> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut timeout = default_timeout();

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--method" => {
                method = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--method requires an RPC method name".to_owned())?
                        .clone(),
                );
                index += 2;
            }
            "--params" => {
                params_raw = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--params requires a JSON value".to_owned())?
                        .clone(),
                );
                index += 2;
            }
            "--config" => {
                config_path = Some(PathBuf::from(
                    args.get(index + 1)
                        .ok_or_else(|| "--config requires a file path".to_owned())?,
                ));
                index += 2;
            }
            "--timeout-ms" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "--timeout-ms requires milliseconds".to_owned())?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --timeout-ms value '{raw}'"))?;
                timeout = Duration::from_millis(ms.max(1));
                index += 2;
            }
            arg if arg.starts_with('-') => {
                return Err(format!("unknown flag '{arg}' for dev"));
            }
            positional => {
                if target.is_none() {
                    target = Some(PathBuf::from(positional));
                    index += 1;
                } else {
                    return Err(format!("unexpected positional argument '{positional}'"));
                }
            }
        }
    }

    let target = target
        .ok_or_else(|| "usage: lux-plugin dev <plugin-dir> --method <rpc> [--params <json>] [--config <file>] [--timeout-ms <ms>]".to_owned())?;
    let method = method.ok_or_else(|| "--method is required for dev".to_owned())?;
    let params: Value = match params_raw {
        Some(raw) => serde_json::from_str(&raw)
            .map_err(|error| format!("invalid JSON for --params: {error}"))?,
        None => json!({}),
    };

    let response = dev_call(
        &target,
        &method,
        params,
        config_path.as_deref(),
        timeout,
        true,
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&response).expect("serialize response")
    );
    if response.error.is_some() {
        return Err("plugin returned an RPC error".to_owned());
    }
    Ok(())
}

fn cmd_conformance(args: &[String]) -> Result<(), String> {
    let mut target: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut timeout = default_timeout();

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                config_path = Some(PathBuf::from(
                    args.get(index + 1)
                        .ok_or_else(|| "--config requires a file path".to_owned())?,
                ));
                index += 2;
            }
            "--timeout-ms" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "--timeout-ms requires milliseconds".to_owned())?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --timeout-ms value '{raw}'"))?;
                timeout = Duration::from_millis(ms.max(1));
                index += 2;
            }
            arg if arg.starts_with('-') => {
                return Err(format!("unknown flag '{arg}' for conformance"));
            }
            positional => {
                if target.is_none() {
                    target = Some(PathBuf::from(positional));
                    index += 1;
                } else {
                    return Err(format!("unexpected positional argument '{positional}'"));
                }
            }
        }
    }

    let target = target.ok_or_else(|| {
        "usage: lux-plugin conformance <plugin-dir> [--config <file>] [--timeout-ms <ms>]"
            .to_owned()
    })?;
    let report = run_conformance(&target, config_path.as_deref(), timeout)?;
    println!("Conformance report for {}:", report.plugin_id);
    for check in &report.checks {
        println!(
            "  [{}] {}: {}",
            check.status.to_uppercase(),
            check.name,
            check.detail
        );
    }
    if !report.passed {
        return Err("one or more conformance checks failed".to_owned());
    }
    Ok(())
}

fn print_usage() {
    println!(
        "lux-plugin - Developer CLI for Lux plugins\n\n\
         USAGE:\n\
           lux-plugin validate <dir|manifest.json|zip> [--json]\n\
           lux-plugin schema [--out-dir <dir>]\n\
           lux-plugin dev <plugin-dir> --method <rpc> [--params <json>] [--config <file>] [--timeout-ms <ms>]\n\
           lux-plugin conformance <plugin-dir> [--config <file>] [--timeout-ms <ms>]"
    );
}
