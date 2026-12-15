use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::{Value, json};

use crate::adb::{AdbClient, RealAdb};
use crate::batch::{execute_batch, parse_batch_document};
use crate::cli::{BrowserCmd, Cli, Commands, MacroCmd, RecordCmd, SessionCmd};
use crate::conditions::battery_status;
use crate::devices::resolve_selector_to_serial;
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::state::DeviceStateStore;

const MAX_FLEET_CONCURRENCY: usize = 8;
const MAX_CHILD_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const CHILD_EXEC_TIMEOUT_SECS: f64 = 120.0;

fn sanitize_serial_for_path(serial: &str) -> String {
    serial
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn resolve_fleet_serials(
    adb: &dyn AdbClient,
    serials_csv: Option<&str>,
) -> Result<Vec<String>> {
    resolve_fleet_serials_with_aliases(adb, serials_csv, None)
}

pub fn resolve_fleet_serials_with_aliases(
    adb: &dyn AdbClient,
    serials_csv: Option<&str>,
    state_dir: Option<&Path>,
) -> Result<Vec<String>> {
    let devices = adb.list_devices(10.0)?;
    let online: Vec<String> = devices
        .into_iter()
        .filter(|d| d.state == "device")
        .map(|d| d.serial)
        .collect();

    let raw_targets = if let Some(csv) = serials_csv {
        let wanted: Vec<String> = csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if wanted.is_empty() {
            return Err(PhontrolError::validation(
                "invalid_serials",
                "--serials cannot be empty.",
            ));
        }
        let mut resolved_list = Vec::with_capacity(wanted.len());
        for s in &wanted {
            if online.contains(s) {
                resolved_list.push(s.clone());
            } else if let Some(sdir) = state_dir {
                let concrete = resolve_selector_to_serial(adb, s, sdir, 8.0)?;
                resolved_list.push(concrete);
            } else {
                return Err(PhontrolError::device(
                    "device_unavailable",
                    format!(
                        "Fleet target {s:?} is not online (online: {}).",
                        online.join(", ")
                    ),
                ));
            }
        }
        resolved_list
    } else {
        if online.is_empty() {
            return Err(PhontrolError::device(
                "device_unavailable",
                "No online Android devices attached for fleet command.",
            ));
        }
        online
    };

    // Deduplicate by exact serial AND resolved physical device_key so a phone
    // attached via both USB and Wi-Fi is never targeted twice.
    let mut seen_serials = HashSet::new();
    let mut seen_keys = HashSet::new();
    let mut deduped = Vec::new();
    for ser in raw_targets {
        if !seen_serials.insert(ser.clone()) {
            continue;
        }
        if let Ok(resolved) = adb.resolve_device(Some(&ser), 5.0)
            && !seen_keys.insert(resolved.device_key)
        {
            continue;
        }
        deduped.push(ser);
    }
    Ok(deduped)
}

fn run_bounded_pool<T, R, F>(items: &[T], worker_fn: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let n = items.len();
    if n == 0 {
        return Vec::new();
    }
    let workers = n.min(MAX_FLEET_CONCURRENCY);
    let next_idx = Arc::new(Mutex::new(0usize));
    let out: Arc<Mutex<Vec<Option<R>>>> = Arc::new(Mutex::new((0..n).map(|_| None).collect()));

    thread::scope(|scope| {
        for _ in 0..workers {
            let next_c = next_idx.clone();
            let out_c = out.clone();
            let f = &worker_fn;
            scope.spawn(move || {
                loop {
                    let idx = {
                        let mut guard = next_c.lock().unwrap();
                        if *guard >= n {
                            break;
                        }
                        let i = *guard;
                        *guard += 1;
                        i
                    };
                    let res = f(&items[idx]);
                    out_c.lock().unwrap()[idx] = Some(res);
                }
            });
        }
    });

    Arc::try_unwrap(out)
        .ok()
        .unwrap()
        .into_inner()
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect()
}

pub fn run_fleet_status(adb: &RealAdb, serials: &[String]) -> Value {
    let t_all = Instant::now();
    let results: Vec<Value> = run_bounded_pool(serials, |ser| {
        let t0 = Instant::now();
        let meta = adb.screen_meta(ser, 8.0);
        let bat_res = battery_status(adb, ser, 6.0);
        let ms = t0.elapsed().as_millis() as u64;
        match (meta, bat_res) {
            (Ok(m), Ok(bat)) => json!({
                "serial": ser,
                "ok": true,
                "elapsed_ms": ms,
                "display": m,
                "battery": bat,
            }),
            (Ok(m), Err(be)) => json!({
                "serial": ser,
                "ok": false,
                "elapsed_ms": ms,
                "display": m,
                "battery": Value::Null,
                "error": { "code": be.code, "message": format!("battery query failed: {}", be.message) },
            }),
            (Err(e), _) => json!({
                "serial": ser,
                "ok": false,
                "elapsed_ms": ms,
                "error": { "code": e.code, "message": e.message },
            }),
        }
    });
    let failed = results
        .iter()
        .filter(|r| r["ok"].as_bool() != Some(true))
        .count();
    json!({
        "total": results.len(),
        "succeeded": results.len() - failed,
        "failed": failed,
        "elapsed_ms": t_all.elapsed().as_millis() as u64,
        "devices": results,
    })
}

pub fn run_fleet_macro(
    adb: &RealAdb,
    state_dir: &Path,
    serials: &[String],
    macro_path: &Path,
    continue_on_error: bool,
    lock_timeout: f64,
) -> Result<(Value, i32)> {
    // Parse and validate the macro ONCE up front and share immutable steps across workers.
    let raw = std::fs::read_to_string(macro_path).map_err(|e| {
        PhontrolError::validation(
            "file_not_found",
            format!("Macro file not found ({}): {e}", macro_path.display()),
        )
    })?;
    let steps = parse_batch_document(&raw)?;
    if serials.len() > 1 {
        for step in &steps {
            let act = step["action"].as_str().unwrap_or("");
            if act == "shot"
                && !step
                    .get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.contains("{serial}"))
            {
                return Err(PhontrolError::validation(
                    "shared_output_conflict",
                    "Multi-device fleet macro contains a `shot` step without a `{serial}` placeholder in `path`, which would overwrite files across phones.",
                ));
            }
        }
    }

    let t_all = Instant::now();
    let results: Vec<(Value, i32)> = run_bounded_pool(serials, |ser| {
        let t0 = Instant::now();
        let resolved = match adb.resolve_device(Some(ser), 8.0) {
            Ok(d) => d,
            Err(e) => {
                return (
                    json!({
                        "serial": ser,
                        "ok": false,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                        "error": { "code": e.code, "message": e.message },
                    }),
                    e.exit_code,
                );
            }
        };
        let store = match DeviceStateStore::new(state_dir.to_path_buf(), &resolved.device_key) {
            Ok(s) => s,
            Err(e) => {
                return (
                    json!({
                        "serial": ser,
                        "ok": false,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                        "error": { "code": e.code, "message": e.message },
                    }),
                    e.exit_code,
                );
            }
        };
        let _guard = match store.lock(lock_timeout) {
            Ok(g) => g,
            Err(e) => {
                return (
                    json!({
                        "serial": ser,
                        "ok": false,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                        "error": { "code": e.code, "message": e.message },
                    }),
                    e.exit_code,
                );
            }
        };
        // Expand any {serial} placeholder per device on a cloned step list.
        let safe_ser = sanitize_serial_for_path(ser);
        let dev_steps: Vec<serde_json::Map<String, Value>> = steps
            .iter()
            .map(|st| {
                let mut cloned = st.clone();
                if cloned.get("action").and_then(Value::as_str) == Some("shot")
                    && let Some(p) = cloned.get("path").and_then(Value::as_str)
                {
                    let replaced = p.replace("{serial}", &safe_ser);
                    cloned.insert("path".to_string(), json!(replaced));
                }
                cloned
            })
            .collect();
        let drv = PhoneDriver::new(adb, resolved, store);
        let (rep, code) = execute_batch(&drv, &dev_steps, continue_on_error);
        (
            json!({
                "serial": ser,
                "ok": code == 0,
                "exit_code": code,
                "elapsed_ms": t0.elapsed().as_millis() as u64,
                "report": rep,
            }),
            code,
        )
    });

    let first_err = results
        .iter()
        .map(|(_, c)| *c)
        .find(|&c| c != 0)
        .unwrap_or(0);
    let devices: Vec<Value> = results.into_iter().map(|(v, _)| v).collect();
    let failed = devices
        .iter()
        .filter(|r| r["ok"].as_bool() != Some(true))
        .count();
    let report = json!({
        "macro": macro_path.to_string_lossy(),
        "total": devices.len(),
        "succeeded": devices.len() - failed,
        "failed": failed,
        "elapsed_ms": t_all.elapsed().as_millis() as u64,
        "devices": devices,
    });
    Ok((report, first_err))
}

fn validate_fleet_exec_args(sub_args: &[String], multi_device: bool) -> Result<()> {
    if sub_args.is_empty() {
        return Err(PhontrolError::validation(
            "missing_command",
            "Provide a phontrol subcommand to run across the fleet (e.g. `phontrol fleet exec -- wake`).",
        ));
    }

    // Reject global routing flags anywhere before `--` so a child can NEVER redirect
    // its execution to a different phone or state directory than the parent reports.
    for arg in sub_args {
        if arg == "--" {
            break;
        }
        if arg == "-s"
            || arg == "--serial"
            || arg.starts_with("--serial=")
            || (arg.starts_with("-s") && arg.len() > 2)
            || arg == "--state-dir"
            || arg.starts_with("--state-dir=")
            || arg == "--json"
        {
            return Err(PhontrolError::validation(
                "forbidden_fleet_arg",
                format!(
                    "Cannot pass routing/output flag {arg:?} inside `fleet exec`; use outer `fleet --serials` instead."
                ),
            ));
        }
    }

    // Parse forwarded args with clap BEFORE spawning any worker to validate command shape,
    // reject nested fleet/daemon servers, and guard against shared host output paths.
    let mut probe = Vec::with_capacity(sub_args.len() + 3);
    probe.push("phontrol".to_string());
    probe.push("-s".to_string());
    probe.push("FLEET_PROBE".to_string());
    probe.extend(sub_args.iter().cloned());

    let parsed = Cli::try_parse_from(&probe).map_err(|e| {
        PhontrolError::validation(
            "invalid_fleet_command",
            format!("Invalid `fleet exec` subcommand: {e}"),
        )
    })?;

    if parsed.serial.as_deref() != Some("FLEET_PROBE") {
        return Err(PhontrolError::validation(
            "forbidden_fleet_arg",
            "Forwarded command attempted to override target device serial.",
        ));
    }

    match &parsed.command {
        Commands::Fleet { .. } => {
            return Err(PhontrolError::validation(
                "recursive_fleet",
                "Cannot nest `fleet` inside `fleet exec`.",
            ));
        }
        Commands::Alias { .. } => {
            return Err(PhontrolError::validation(
                "unsupported_fleet_command",
                "Cannot run host-global `alias` management inside `fleet exec`.",
            ));
        }
        Commands::Mcp
        | Commands::IosDaemon { .. }
        | Commands::Mirror(_)
        | Commands::Browser {
            sub: BrowserCmd::Cdp { .. },
        } => {
            return Err(PhontrolError::validation(
                "unsupported_fleet_command",
                "Cannot run long-lived interactive server/daemon (`mirror`/`mcp`/`browser cdp`/`digest --follow`) inside `fleet exec`.",
            ));
        }
        Commands::Digest(d) if d.follow => {
            return Err(PhontrolError::validation(
                "unsupported_fleet_command",
                "Cannot run long-lived interactive server/daemon (`mirror`/`mcp`/`browser cdp`/`digest --follow`) inside `fleet exec`.",
            ));
        }
        Commands::Digest(d) if d.out.is_some() => {
            return Err(PhontrolError::validation(
                "out_requires_follow",
                "`--out` is only supported together with `--follow` (which cannot run inside `fleet exec`).",
            ));
        }
        _ => {}
    }

    if multi_device {
        let host_out_path: Option<String> = match &parsed.command {
            Commands::Shot(a) => Some(a.out_path.to_string_lossy().to_string()),
            Commands::Pull { local_path, .. } => Some(local_path.to_string_lossy().to_string()),
            Commands::Dashcam(a) => Some(a.out_dir.to_string_lossy().to_string()),
            Commands::Screen(a) => a.shot.as_ref().map(|p| p.to_string_lossy().to_string()),
            Commands::DiffShot { out: Some(p), .. } => Some(p.to_string_lossy().to_string()),
            Commands::Record {
                sub: RecordCmd::Start { out_path, .. },
            } => Some(out_path.to_string_lossy().to_string()),
            Commands::Record {
                sub: RecordCmd::Stop {
                    out_path: Some(p), ..
                },
            } => Some(p.to_string_lossy().to_string()),
            Commands::Session {
                sub: SessionCmd::Start { out_dir, .. },
            } => Some(out_dir.to_string_lossy().to_string()),
            Commands::Session {
                sub: SessionCmd::Stop {
                    out_dir: Some(p), ..
                },
            } => Some(p.to_string_lossy().to_string()),
            Commands::Macro {
                sub: MacroCmd::Start { out_path, .. },
            } => Some(out_path.to_string_lossy().to_string()),
            _ => None,
        };
        if let Some(p) = host_out_path
            && !p.contains("{serial}")
        {
            return Err(PhontrolError::validation(
                "shared_output_conflict",
                format!(
                    "Multi-device `fleet exec` output path {p:?} would clobber across phones; include `{{serial}}` in the path (e.g. `out/{{serial}}.png`)."
                ),
            ));
        }
    }

    Ok(())
}

pub fn run_fleet_exec(
    serials: &[String],
    sub_args: &[String],
    state_dir: Option<&Path>,
    lock_timeout: f64,
) -> Result<(Value, i32)> {
    validate_fleet_exec_args(sub_args, serials.len() > 1)?;

    let exe = std::env::current_exe().map_err(|e| {
        PhontrolError::new("io_error", format!("Failed to locate phontrol binary: {e}"))
    })?;

    let t_all = Instant::now();
    let results: Vec<(Value, i32)> = run_bounded_pool(serials, |ser| {
        let t0 = Instant::now();
        let safe_ser = sanitize_serial_for_path(ser);
        let expanded_args: Vec<String> = sub_args
            .iter()
            .map(|a| a.replace("{serial}", &safe_ser))
            .collect();

        let mut cmd = Command::new(&exe);
        cmd.env("PHONTROL_EXACT_SERIAL", "1")
            .arg("-s")
            .arg(ser)
            .arg("--json")
            .arg("--lock-timeout")
            .arg(lock_timeout.to_string());
        if let Some(d) = state_dir {
            cmd.arg("--state-dir").arg(d);
        }
        cmd.args(&expanded_args);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return (
                    json!({
                        "serial": ser,
                        "ok": false,
                        "exit_code": 1,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                        "error": { "code": "exec_failed", "message": e.to_string() },
                    }),
                    1,
                );
            }
        };

        let out_pipe = child.stdout.take().unwrap();
        let err_pipe = child.stderr.take().unwrap();
        let out_h = thread::spawn(move || {
            let mut b = Vec::new();
            let _ = out_pipe
                .take((MAX_CHILD_OUTPUT_BYTES + 1) as u64)
                .read_to_end(&mut b);
            b
        });
        let err_h = thread::spawn(move || {
            let mut b = Vec::new();
            let _ = err_pipe
                .take((MAX_CHILD_OUTPUT_BYTES + 1) as u64)
                .read_to_end(&mut b);
            b
        });

        let deadline = Instant::now() + Duration::from_secs_f64(CHILD_EXEC_TIMEOUT_SECS);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err("timed out");
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = child.kill();
                    break Err("wait failed");
                }
            }
        };

        let out_b = out_h.join().unwrap_or_default();
        let err_b = err_h.join().unwrap_or_default();

        match status {
            Ok(st) => {
                let code = st.code().unwrap_or(1);
                let stdout = String::from_utf8_lossy(&out_b).trim().to_string();
                let stderr = String::from_utf8_lossy(&err_b).trim().to_string();
                let parsed = serde_json::from_str::<Value>(&stdout).ok();
                (
                    json!({
                        "serial": ser,
                        "ok": code == 0,
                        "exit_code": code,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                        "output": parsed.unwrap_or_else(|| json!(stdout)),
                        "stderr": if stderr.is_empty() { Value::Null } else { json!(stderr) },
                    }),
                    code,
                )
            }
            Err(reason) => (
                json!({
                    "serial": ser,
                    "ok": false,
                    "exit_code": crate::errors::EXIT_TIMEOUT,
                    "elapsed_ms": t0.elapsed().as_millis() as u64,
                    "error": { "code": "exec_timeout", "message": format!("Fleet child {reason} after {CHILD_EXEC_TIMEOUT_SECS:.0}s") },
                }),
                crate::errors::EXIT_TIMEOUT,
            ),
        }
    });

    let first_err = results
        .iter()
        .map(|(_, c)| *c)
        .find(|&c| c != 0)
        .unwrap_or(0);
    let devices: Vec<Value> = results.into_iter().map(|(v, _)| v).collect();
    let failed = devices
        .iter()
        .filter(|r| r["ok"].as_bool() != Some(true))
        .count();
    let report = json!({
        "command": sanitize_fleet_command_args(sub_args),
        "total": devices.len(),
        "succeeded": devices.len() - failed,
        "failed": failed,
        "elapsed_ms": t_all.elapsed().as_millis() as u64,
        "devices": devices,
    });
    Ok((report, first_err))
}

/// Redact sensitive `--field Label=Value` values in fleet JSON reports.
pub fn sanitize_fleet_command_args(sub_args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(sub_args.len());
    let mut redact_next = false;
    for arg in sub_args {
        if redact_next {
            let masked = match arg.split_once('=') {
                Some((k, _)) => format!("{k}=<redacted>"),
                None => "<redacted>".to_string(),
            };
            out.push(masked);
            redact_next = false;
        } else if arg == "--field" {
            out.push(arg.clone());
            redact_next = true;
        } else if let Some(rest) = arg.strip_prefix("--field=") {
            let masked = match rest.split_once('=') {
                Some((k, _)) => format!("--field={k}=<redacted>"),
                None => "--field=<redacted>".to_string(),
            };
            out.push(masked);
        } else {
            out.push(arg.clone());
        }
    }
    out
}
