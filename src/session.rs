use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::adb::validate_package_name;
use crate::diagnostics::{fetch_package_logs, fetch_vitals};
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::media::{MAX_RECORD_SECONDS, record_start, record_status, record_stop, take_screenshot};
use crate::state::{atomic_write_json, atomic_write_text, unix_secs_f64};

fn scan_system_crashes(raw_logcat: &str, max_lines: usize) -> Vec<String> {
    static CRASH_RE: OnceLock<Regex> = OnceLock::new();
    let re = CRASH_RE
        .get_or_init(|| Regex::new(r"(?:FATAL EXCEPTION:|ANR in |Fatal signal \d+)").unwrap());
    let mut matched = Vec::new();
    let mut capture_rem = 0usize;
    for line in raw_logcat.lines() {
        if re.is_match(line) {
            matched.push(line.to_string());
            capture_rem = 25;
            continue;
        }
        if capture_rem > 0 {
            if ["AndroidRuntime", "ActivityManager", "DEBUG", "libc"]
                .iter()
                .any(|t| line.contains(t))
            {
                matched.push(line.to_string());
                capture_rem -= 1;
            } else {
                capture_rem = 0;
            }
        }
    }
    if matched.len() > max_lines {
        matched.split_off(matched.len() - max_lines)
    } else {
        matched
    }
}

pub fn session_start(
    driver: &PhoneDriver<'_>,
    out_dir: &Path,
    pkg: Option<&str>,
    record: bool,
    max_seconds: u32,
    bit_rate: u32,
    size: Option<&str>,
) -> Result<Value> {
    if let Some(existing) = driver.store.load_session() {
        return Err(PhontrolError::new(
            "session_already_active",
            format!(
                "QA session is already active (out_dir={}). Run `phontrol session stop` first.",
                existing
                    .get("out_dir")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ),
        ));
    }
    if let Some(p) = pkg {
        validate_package_name(p)?;
    }
    if !(1..=MAX_RECORD_SECONDS).contains(&max_seconds) {
        return Err(PhontrolError::validation(
            "invalid_max_seconds",
            format!("--max-seconds must be in 1..{MAX_RECORD_SECONDS}."),
        ));
    }

    let resolved_out = if out_dir.is_absolute() {
        out_dir.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(out_dir)
    };
    fs::create_dir_all(&resolved_out).map_err(|e| {
        PhontrolError::new("io_error", format!("Failed to create session dir: {e}"))
    })?;

    if let Some(p) = pkg {
        let _ = driver.adb.shell_args(
            &driver.device.serial,
            &["dumpsys", "gfxinfo", p, "reset"],
            8.0,
            false,
        );
    }

    let dev_epoch = driver
        .adb
        .shell_args(&driver.device.serial, &["date", "+%s"], 5.0, false)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let host_start = unix_secs_f64();

    let baseline = fetch_vitals(driver.adb, &driver.device.serial, pkg, 12.0)?;
    atomic_write_json(&resolved_out.join("vitals_start.json"), &baseline)?;

    let mut recording = false;
    if record {
        record_start(
            driver.adb,
            &driver.device.serial,
            &driver.store,
            &resolved_out.join("video.mp4"),
            max_seconds,
            bit_rate,
            size,
            true,
        )?;
        recording = true;
    }

    let journal = json!({
        "out_dir": resolved_out.to_string_lossy(),
        "package": pkg,
        "record": record,
        "started_at": host_start,
        "device_start_epoch": dev_epoch,
    });
    driver.store.save_session(&journal)?;

    Ok(json!({
        "started": true,
        "out_dir": resolved_out.to_string_lossy(),
        "package": pkg,
        "recording": recording,
        "started_at": host_start,
    }))
}

pub fn session_status(driver: &PhoneDriver<'_>) -> Value {
    let Some(journal) = driver.store.load_session() else {
        return json!({ "active": false });
    };
    let started_at = journal
        .get("started_at")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_secs_f64);
    let rec = record_status(driver.adb, &driver.device.serial, &driver.store);
    let rec_status = rec.get("status").and_then(Value::as_str).unwrap_or("idle");
    json!({
        "active": true,
        "out_dir": journal.get("out_dir"),
        "package": journal.get("package"),
        "record_requested": journal.get("record").and_then(Value::as_bool).unwrap_or(false),
        "recording_active": rec_status == "running",
        "recording_status": rec_status,
        "elapsed_sec": ((unix_secs_f64() - started_at).max(0.0) * 100.0).round() / 100.0,
    })
}

pub fn session_stop(driver: &PhoneDriver<'_>, out_dir_override: Option<&Path>) -> Result<Value> {
    let Some(journal) = driver.store.load_session() else {
        return Err(PhontrolError::new(
            "no_active_session",
            "No active QA session. Start one with `phontrol session start`.",
        ));
    };
    let out_dir = match out_dir_override {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => std::env::current_dir().unwrap_or_default().join(p),
        None => PathBuf::from(
            journal
                .get("out_dir")
                .and_then(Value::as_str)
                .unwrap_or("."),
        ),
    };
    fs::create_dir_all(&out_dir)
        .map_err(|e| PhontrolError::new("io_error", format!("Failed to create output dir: {e}")))?;

    let pkg = journal
        .get("package")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let record_req = journal
        .get("record")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let started_at = journal
        .get("started_at")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_secs_f64);
    let elapsed_sec = (unix_secs_f64() - started_at).max(1.0);

    let mut warnings: Vec<String> = Vec::new();
    let mut video_info: Option<Value> = None;
    let mut video_artifact: Option<String> = None;

    if record_req {
        match record_stop(
            driver.adb,
            &driver.device.serial,
            &driver.store,
            Some(&out_dir.join("video.mp4")),
            true,
        ) {
            Ok(v) => {
                video_artifact = v
                    .get("path")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                video_info = Some(v);
            }
            Err(e) => warnings.push(format!("record_stop failed: {e}")),
        }
    }

    let final_vitals = match fetch_vitals(driver.adb, &driver.device.serial, pkg.as_deref(), 12.0) {
        Ok(v) => {
            atomic_write_json(&out_dir.join("vitals.json"), &v)?;
            v
        }
        Err(e) => {
            warnings.push(format!("vitals failed: {e}"));
            let err_v = json!({ "error": e.message });
            atomic_write_json(&out_dir.join("vitals.json"), &err_v)?;
            json!({})
        }
    };

    let mut crash_entries: Vec<Value> = Vec::new();
    let mut anr_entries: Vec<Value> = Vec::new();
    let mut log_lines: Vec<String> = Vec::new();
    let mut logs_collected = false;

    let since_sec = (elapsed_sec as u64) + 5;
    let log_res: Result<()> = (|| {
        if let Some(ref p) = pkg {
            let log_data = fetch_package_logs(
                driver.adb,
                &driver.device.serial,
                p,
                Some(since_sec),
                500,
                "I",
                false,
                false,
                15.0,
            )?;
            if let Some(arr) = log_data.get("entries").and_then(Value::as_array) {
                for e in arr {
                    if let Some(l) = e.get("line").and_then(Value::as_str) {
                        log_lines.push(l.to_string());
                    }
                }
            }
            // Dedicated crash_only pass prevents >500 normal log lines from evicting crashes/ANRs.
            let crash_data = fetch_package_logs(
                driver.adb,
                &driver.device.serial,
                p,
                Some(since_sec),
                500,
                "I",
                true,
                false,
                15.0,
            )?;
            if let Some(arr) = crash_data.get("entries").and_then(Value::as_array) {
                for e in arr {
                    match e.get("attribution").and_then(Value::as_str) {
                        Some("crash_block") => crash_entries.push(e.clone()),
                        Some("anr_block") => anr_entries.push(e.clone()),
                        _ => {}
                    }
                }
            }
        } else {
            let mut args = vec![
                "logcat",
                "-d",
                "-v",
                "threadtime",
                "-b",
                "main,system,crash",
            ];
            let t_arg: String;
            if let Some(ds) = journal.get("device_start_epoch").and_then(Value::as_u64)
                && ds > 0
            {
                t_arg = format!("{}.000", ds.saturating_sub(2));
                args.push("-T");
                args.push(&t_arg);
            }
            let raw = driver
                .adb
                .shell_args(&driver.device.serial, &args, 15.0, true)?;
            let all_lines: Vec<String> = raw.lines().map(ToString::to_string).collect();
            let start = all_lines.len().saturating_sub(500);
            log_lines = all_lines[start..].to_vec();
            for line in scan_system_crashes(&raw, 300) {
                let entry = json!({ "line": line });
                if line.contains("ANR in ") {
                    anr_entries.push(entry);
                } else {
                    crash_entries.push(entry);
                }
            }
        }
        Ok(())
    })();

    match log_res {
        Ok(()) => logs_collected = true,
        Err(e) => warnings.push(format!("logs failed: {e}")),
    }

    let logs_txt = if log_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", log_lines.join("\n"))
    };
    atomic_write_text(&out_dir.join("logs.txt"), &logs_txt)?;
    atomic_write_json(
        &out_dir.join("crashes.json"),
        &json!({
            "package": pkg,
            "crash_lines": crash_entries.len(),
            "anr_lines": anr_entries.len(),
            "crashes": crash_entries,
            "anrs": anr_entries,
        }),
    )?;

    let mut last_screen_path: Option<String> = None;
    match driver.capture_screen(false, "default", "off", Some(120), Some(80), false, None) {
        Ok(sd) => {
            let sp = out_dir.join("last_screen.txt");
            let rendered = sd.get("rendered").and_then(Value::as_str).unwrap_or("");
            atomic_write_text(&sp, &format!("{rendered}\n"))?;
            last_screen_path = Some(sp.to_string_lossy().to_string());
        }
        Err(e) => warnings.push(format!("last_screen failed: {e}")),
    }

    let mut last_shot_path: Option<String> = None;
    let shot_p = out_dir.join("last_screen.png");
    match take_screenshot(
        driver.adb,
        &driver.device.serial,
        &shot_p,
        0,
        80,
        true,
        12.0,
        None,
        false,
        200,
        None,
    ) {
        Ok(_) => last_shot_path = Some(shot_p.to_string_lossy().to_string()),
        Err(e) => warnings.push(format!("last_screenshot failed: {e}")),
    }

    let has_crash = !crash_entries.is_empty() || !anr_entries.is_empty();
    let status = if has_crash {
        "crash_detected"
    } else if !logs_collected {
        "incomplete"
    } else {
        "ok"
    };

    let summary = json!({
        "status": status,
        "logs_collected": logs_collected,
        "out_dir": out_dir.to_string_lossy(),
        "package": pkg,
        "duration_sec": (elapsed_sec * 100.0).round() / 100.0,
        "crash_lines": crash_entries.len(),
        "anr_lines": anr_entries.len(),
        "log_lines": log_lines.len(),
        "memory": final_vitals.get("memory"),
        "gfxinfo": final_vitals.get("gfxinfo"),
        "battery": final_vitals.get("battery"),
        "video": video_info,
        "artifacts": {
            "summary": out_dir.join("summary.json").to_string_lossy(),
            "vitals": out_dir.join("vitals.json").to_string_lossy(),
            "logs": out_dir.join("logs.txt").to_string_lossy(),
            "crashes": out_dir.join("crashes.json").to_string_lossy(),
            "last_screen": last_screen_path,
            "last_screenshot": last_shot_path,
            "video": video_artifact,
        },
        "warnings": warnings,
    });
    atomic_write_json(&out_dir.join("summary.json"), &summary)?;
    driver.store.clear_session();
    Ok(summary)
}

pub fn format_session_summary(summary: &Value) -> String {
    let mut lines = vec![
        format!(
            "session {} duration={}s out={}",
            summary["status"].as_str().unwrap_or("unknown"),
            summary["duration_sec"],
            summary["out_dir"].as_str().unwrap_or("")
        ),
        format!(
            "crashes={} anrs={} logs={}",
            summary["crash_lines"], summary["anr_lines"], summary["log_lines"]
        ),
    ];
    if let Some(gfx) = summary.get("gfxinfo")
        && gfx.get("available").and_then(Value::as_bool) == Some(true)
    {
        lines.push(format!(
            "gfx frames={} janky={} ({}%) p90={}ms p99={}ms",
            gfx["total_frames"],
            gfx["janky_frames"],
            gfx["janky_pct"],
            gfx["p90_ms"],
            gfx["p99_ms"]
        ));
    }
    if let Some(mem) = summary.get("memory")
        && mem.get("available").and_then(Value::as_bool) == Some(true)
    {
        lines.push(format!("memory pss={}KB", mem["total_pss_kb"]));
    }
    if let Some(warns) = summary.get("warnings").and_then(Value::as_array)
        && !warns.is_empty()
    {
        let joined: Vec<&str> = warns.iter().filter_map(Value::as_str).collect();
        lines.push(format!("warnings: {}", joined.join("; ")));
    }
    lines.join("\n")
}
