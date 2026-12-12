use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adb::{AdbClient, validate_package_name};
use crate::errors::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub attribution: String,
    pub level: String,
    pub tag: String,
    pub pid: Option<u32>,
    pub line: String,
}

fn level_rank(level: &str) -> u8 {
    match level.to_uppercase().as_str() {
        "V" => 0,
        "D" => 1,
        "I" => 2,
        "W" => 3,
        "E" => 4,
        "F" => 5,
        _ => 2,
    }
}

pub fn find_package_pids(
    adb: &dyn AdbClient,
    serial: &str,
    pkg: &str,
    timeout_sec: f64,
) -> Result<HashSet<u32>> {
    validate_package_name(pkg)?;
    let out = adb.shell_args(serial, &["ps", "-A", "-o", "PID,NAME"], timeout_sec, false)?;
    let mut pids = HashSet::new();
    let prefix = format!("{pkg}:");
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let Ok(pid) = parts[0].parse::<u32>() else {
            continue;
        };
        let proc_name = *parts.last().unwrap();
        if proc_name == pkg || proc_name.starts_with(&prefix) {
            pids.insert(pid);
        }
    }
    Ok(pids)
}

pub fn filter_logcat_lines(
    raw_logcat: &str,
    pkg: &str,
    live_pids: &HashSet<u32>,
    min_level: &str,
    crash_only: bool,
    strict_attribution: bool,
    max_lines: usize,
) -> (Vec<LogEntry>, bool) {
    static LINE_RE: OnceLock<Regex> = OnceLock::new();
    let line_re = LINE_RE.get_or_init(|| {
        Regex::new(
            r"^(?P<ts>\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\.\d{3})\s+(?P<pid>\d+)\s+(?P<tid>\d+)\s+(?P<level>[VDIWEF])\s+(?P<tag>[^:]+?)\s*:\s?(?P<msg>.*)$",
        )
        .unwrap()
    });
    let escaped = regex::escape(pkg);
    let anr_re = Regex::new(&format!(r"ANR in {escaped}(?:$|\s|\(|:)")).unwrap();
    let mention_re = Regex::new(&format!(
        r"(?:^|[^A-Za-z0-9_.]){escaped}(?:$|[^A-Za-z0-9_.])"
    ))
    .unwrap();

    let min_rank = level_rank(min_level);
    let mut matched: Vec<LogEntry> = Vec::new();
    let mut in_crash_pid: Option<u32> = None;
    let mut in_anr_pid: Option<u32> = None;
    let mut pending_crash_header: Option<(u32, String, String, String)> = None;

    for raw_line in raw_logcat.lines() {
        let Some(cap) = line_re.captures(raw_line) else {
            continue;
        };
        let pid: u32 = cap["pid"].parse().unwrap_or(0);
        let level = cap["level"].to_string();
        let tag = cap["tag"].trim().to_string();
        let msg = &cap["msg"];

        if tag == "AndroidRuntime" && msg.contains("FATAL EXCEPTION:") {
            pending_crash_header = Some((pid, level, tag, raw_line.to_string()));
            in_crash_pid = None;
            continue;
        }

        if let Some((hp, hl, ht, hline)) = pending_crash_header.take()
            && pid == hp
            && tag == "AndroidRuntime"
        {
            let p_exact = format!("Process: {pkg}");
            let matches_pkg = msg.contains(&format!("{p_exact},"))
                || msg.contains(&format!("{p_exact}:"))
                || msg.ends_with(&p_exact);
            if matches_pkg {
                in_crash_pid = Some(pid);
                matched.push(LogEntry {
                    attribution: "crash_block".to_string(),
                    level: hl,
                    tag: ht,
                    pid: Some(pid),
                    line: hline,
                });
                matched.push(LogEntry {
                    attribution: "crash_block".to_string(),
                    level,
                    tag,
                    pid: Some(pid),
                    line: raw_line.to_string(),
                });
                continue;
            }
        }

        if let Some(cp) = in_crash_pid {
            if pid == cp && tag == "AndroidRuntime" {
                matched.push(LogEntry {
                    attribution: "crash_block".to_string(),
                    level,
                    tag,
                    pid: Some(pid),
                    line: raw_line.to_string(),
                });
                continue;
            }
            in_crash_pid = None;
        }

        if tag == "ActivityManager" && anr_re.is_match(msg) {
            in_anr_pid = Some(pid);
            matched.push(LogEntry {
                attribution: "anr_block".to_string(),
                level,
                tag,
                pid: Some(pid),
                line: raw_line.to_string(),
            });
            continue;
        }

        if let Some(ap) = in_anr_pid {
            if pid == ap
                && tag == "ActivityManager"
                && (msg.starts_with("PID:")
                    || msg.starts_with("Reason:")
                    || msg.starts_with("Load:")
                    || msg.starts_with("CPU usage")
                    || msg.starts_with("  "))
            {
                matched.push(LogEntry {
                    attribution: "anr_block".to_string(),
                    level,
                    tag,
                    pid: Some(pid),
                    line: raw_line.to_string(),
                });
                continue;
            }
            in_anr_pid = None;
        }

        // Native crash attribution (Unity/Godot/Vulkan/C++ tombstones & Fatal signal).
        if (tag == "DEBUG"
            && (msg.contains(&format!(">>> {pkg} <<<"))
                || (live_pids.contains(&pid)
                    && (msg.contains("signal ") || msg.contains("backtrace:")))))
            || (tag == "libc" && msg.contains("Fatal signal") && live_pids.contains(&pid))
        {
            matched.push(LogEntry {
                attribution: "native_crash".to_string(),
                level,
                tag,
                pid: Some(pid),
                line: raw_line.to_string(),
            });
            continue;
        }

        if crash_only || level_rank(&level) < min_rank {
            continue;
        }

        if live_pids.contains(&pid) {
            matched.push(LogEntry {
                attribution: "pid_match".to_string(),
                level,
                tag,
                pid: Some(pid),
                line: raw_line.to_string(),
            });
        } else if !strict_attribution && mention_re.is_match(msg) {
            matched.push(LogEntry {
                attribution: "pkg_mention".to_string(),
                level,
                tag,
                pid: Some(pid),
                line: raw_line.to_string(),
            });
        }
    }

    let truncated = matched.len() > max_lines;
    if truncated {
        let start = matched.len() - max_lines;
        matched = matched.split_off(start);
    }
    (matched, truncated)
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_package_logs(
    adb: &dyn AdbClient,
    serial: &str,
    pkg: &str,
    since_seconds: Option<u64>,
    max_lines: usize,
    min_level: &str,
    crash_only: bool,
    strict_attribution: bool,
    timeout_sec: f64,
) -> Result<Value> {
    validate_package_name(pkg)?;
    let live_pids = find_package_pids(adb, serial, pkg, timeout_sec.min(6.0))?;
    let mut args = vec![
        "logcat",
        "-d",
        "-v",
        "threadtime",
        "-b",
        "main,system,crash",
    ];
    let since_arg: String;
    if let Some(since) = since_seconds
        && since > 0
    {
        let dev_ts = adb
            .shell_args(serial, &["date", "+%s"], 5.0, false)?
            .trim()
            .to_string();
        if let Ok(ts) = dev_ts.parse::<u64>() {
            since_arg = format!("{}.000", ts.saturating_sub(since));
            args.push("-T");
            args.push(&since_arg);
        }
    }
    let raw = adb.shell_args(serial, &args, timeout_sec, true)?;
    let (entries, truncated) = filter_logcat_lines(
        &raw,
        pkg,
        &live_pids,
        min_level,
        crash_only,
        strict_attribution,
        max_lines,
    );
    let mut sorted_pids: Vec<u32> = live_pids.into_iter().collect();
    sorted_pids.sort();
    Ok(json!({
        "package": pkg,
        "live_pids": sorted_pids,
        "count": entries.len(),
        "truncated": truncated,
        "note": "pid_match uses current live PIDs and is best-effort across historical PID reuse.",
        "entries": entries,
    }))
}

pub fn parse_gfxinfo(raw: &str) -> Value {
    let find_u64 = |pat: &str| -> Option<u64> {
        Regex::new(pat)
            .ok()?
            .captures(raw)?
            .get(1)?
            .as_str()
            .parse()
            .ok()
    };
    let total = find_u64(r"Total frames rendered:\s*(\d+)").unwrap_or(0);
    if total == 0 {
        return json!({
            "available": false,
            "reason": "No HWUI frame data (app idle, or renders via SurfaceView/Vulkan/OpenGL game surface).",
        });
    }
    let janky_cap = Regex::new(r"Janky frames:\s*(\d+)\s*\(([\d.]+)%\)")
        .ok()
        .and_then(|re| re.captures(raw));
    let janky_frames = janky_cap.as_ref().and_then(|c| c[1].parse::<u64>().ok());
    let janky_pct = janky_cap.as_ref().and_then(|c| c[2].parse::<f64>().ok());
    json!({
        "available": true,
        "total_frames": total,
        "janky_frames": janky_frames,
        "janky_pct": janky_pct,
        "p50_ms": find_u64(r"50th percentile:\s*(\d+)ms"),
        "p90_ms": find_u64(r"90th percentile:\s*(\d+)ms"),
        "p95_ms": find_u64(r"95th percentile:\s*(\d+)ms"),
        "p99_ms": find_u64(r"99th percentile:\s*(\d+)ms"),
    })
}

pub fn fetch_vitals(
    adb: &dyn AdbClient,
    serial: &str,
    pkg: Option<&str>,
    timeout_sec: f64,
) -> Result<Value> {
    let bat_raw = adb.shell_args(serial, &["dumpsys", "battery"], timeout_sec, false)?;
    let find_i64 = |pat: &str| -> Option<i64> {
        Regex::new(pat)
            .ok()?
            .captures(&bat_raw)?
            .get(1)?
            .as_str()
            .parse()
            .ok()
    };
    let find_bool = |pat: &str| -> Option<bool> {
        Some(Regex::new(pat).ok()?.captures(&bat_raw)?.get(1)?.as_str() == "true")
    };
    let battery = json!({
        "level_pct": find_i64(r"level:\s*(\d+)"),
        "temp_c": find_i64(r"temperature:\s*(-?\d+)").map(|v| (v as f64 / 10.0 * 10.0).round() / 10.0),
        "usb_powered": find_bool(r"USB powered:\s*(true|false)"),
        "ac_powered": find_bool(r"AC powered:\s*(true|false)"),
    });

    let therm_cmd = r#"for z in /sys/class/thermal/thermal_zone*; do t=$(cat $z/type 2>/dev/null); v=$(cat $z/temp 2>/dev/null); if [ -n "$t" ] && [ -n "$v" ]; then echo "$t=$v"; fi; done | head -n 8"#;
    let therm_raw = adb.shell_raw(serial, therm_cmd, 6.0, false)?.stdout;
    let mut zones: BTreeMap<String, f64> = BTreeMap::new();
    for line in therm_raw.lines() {
        if let Some((k, v)) = line.split_once('=')
            && let Ok(mut val) = v.trim().parse::<f64>()
        {
            if val.abs() > 200.0 {
                val = (val / 100.0).round() / 10.0;
            }
            zones.insert(k.trim().to_string(), val);
        }
    }

    let meta = adb.screen_meta(serial, timeout_sec)?;
    let mut result = json!({
        "display": meta,
        "battery": battery,
        "thermal": { "available": !zones.is_empty(), "zones_c": zones },
    });

    if let Some(p) = pkg {
        validate_package_name(p)?;
        let mem_raw = adb.shell_args(serial, &["dumpsys", "meminfo", p], timeout_sec, false)?;
        let pss = Regex::new(r"TOTAL(?:\s+PSS)?:\s*(\d+)")
            .ok()
            .and_then(|re| re.captures(&mem_raw))
            .and_then(|c| c[1].parse::<u64>().ok());
        if mem_raw.contains("No process found") {
            result["memory"] = json!({ "available": false, "reason": "not_running" });
        } else if let Some(kb) = pss {
            result["memory"] = json!({ "available": true, "total_pss_kb": kb });
        } else {
            result["memory"] = json!({ "available": false, "reason": "not_running" });
        }
        let gfx_raw = adb.shell_args(serial, &["dumpsys", "gfxinfo", p], timeout_sec, false)?;
        result["gfxinfo"] = parse_gfxinfo(&gfx_raw);
    }

    Ok(result)
}
