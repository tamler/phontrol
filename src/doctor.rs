use std::path::Path;

use serde_json::{Value, json};

use crate::adb::{
    AdbClient, RealAdb, classify_host_security, find_adb_binary, resolve_adb_endpoint,
};
use crate::devices::resolve_device_with_aliases;
use crate::ios::DevicePlatform;
use crate::ios::discovery::list_all_ios_devices;
use crate::ocr::probe_ocr_backend;
use crate::state::resolve_state_dir;
use crate::u2::{U2_IME_ID, u2_ping};

fn find_in_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

pub fn run_doctor(serial_flag: Option<&str>) -> Value {
    let sdir = resolve_state_dir(None);
    run_doctor_with_state_dir(serial_flag, &sdir)
}

pub fn run_doctor_with_state_dir(serial_flag: Option<&str>, state_dir: &Path) -> Value {
    let mut checks: Vec<Value> = Vec::new();
    let mut add = |name: &str, status: &str, detail: String| {
        checks.push(json!({ "name": name, "status": status, "detail": detail }));
    };

    add(
        "runtime",
        "pass",
        format!(
            "phontrol {} ({}/{})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );

    let endpoint = match resolve_adb_endpoint() {
        Ok(ep) => {
            let sec = classify_host_security(&ep.host);
            let (status, detail) = match sec {
                "loopback" => ("pass", format!("{}:{} (loopback)", ep.host, ep.port)),
                "cgnat_or_tailscale" => (
                    "warn",
                    format!(
                        "{}:{} (100.64.0.0/10 — verify host routes this address over Tailscale WireGuard, not carrier CGNAT)",
                        ep.host, ep.port
                    ),
                ),
                _ => (
                    "warn",
                    format!(
                        "{}:{} (remote_unencrypted — ADB TCP is unencrypted; prefer loopback or Tailscale)",
                        ep.host, ep.port
                    ),
                ),
            };
            add("adb_endpoint", status, detail);
            Some(ep)
        }
        Err(e) => {
            add("adb_endpoint", "fail", e.message);
            None
        }
    };

    let adb_client: Option<RealAdb> = match endpoint {
        Some(ep) => {
            let bin_opt = find_adb_binary().ok();
            let client = RealAdb {
                adb_bin: bin_opt.clone(),
                endpoint: ep,
            };
            if let Ok(ver_hex) = client.tcp_host_query("host:version", 3.0) {
                let trimmed = ver_hex.trim();
                if !trimmed.is_empty()
                    && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
                    && let Ok(ver_num) = u32::from_str_radix(trimmed, 16)
                {
                    let (status, cli_note) = match bin_opt.as_deref() {
                        Some(b) => ("pass", format!("; cli={b}")),
                        None => (
                            "warn",
                            "; native TCP active (shell/devices/screencap work without `adb`; install `adb` for push/pull/install/wifi)".to_string(),
                        ),
                    };
                    add(
                        "adb",
                        status,
                        format!("native TCP wire protocol v{ver_num}{cli_note}"),
                    );
                    Some(client)
                } else {
                    add(
                        "adb",
                        "fail",
                        format!("ADB server returned malformed host:version reply {trimmed:?}"),
                    );
                    None
                }
            } else if let Some(ref bin) = bin_opt {
                match client.run(&["version"], None, 5.0, false) {
                    Ok(out) if out.returncode == 0 => {
                        let first = out.stdout.lines().next().unwrap_or("adb").trim();
                        add("adb", "pass", format!("{first} ({bin})"));
                        Some(client)
                    }
                    Ok(out) => {
                        add(
                            "adb",
                            "fail",
                            format!(
                                "adb version failed (exit {}): {}",
                                out.returncode,
                                out.stderr.trim()
                            ),
                        );
                        None
                    }
                    Err(e) => {
                        add("adb", "fail", e.message);
                        None
                    }
                }
            } else {
                add(
                    "adb",
                    "fail",
                    "No running ADB TCP server and `adb` not found on PATH.".to_string(),
                );
                None
            }
        }
        None => None,
    };

    if let Some(ref adb) = adb_client {
        match adb.list_devices(8.0) {
            Ok(devices) => {
                let online: Vec<_> = devices.iter().filter(|d| d.state == "device").collect();
                let requested = serial_flag
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        std::env::var("PHONTROL_SERIAL")
                            .ok()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                    });
                let target_serial = if let Some(ref req) = requested {
                    match resolve_device_with_aliases(adb, Some(req), state_dir, 8.0) {
                        Ok(resolved) => {
                            if resolved.serial == *req {
                                add("devices", "pass", format!("requested {req} online"));
                            } else {
                                add(
                                    "devices",
                                    "pass",
                                    format!("requested alias {req} -> {} online", resolved.serial),
                                );
                            }
                            Some(resolved.serial)
                        }
                        Err(e) => {
                            add("devices", "fail", e.message);
                            None
                        }
                    }
                } else if online.is_empty() {
                    let msg = if devices.is_empty() {
                        "No Android devices connected via ADB.".to_string()
                    } else {
                        format!(
                            "No online devices (attached: {})",
                            devices
                                .iter()
                                .map(|d| format!("{}={}", d.serial, d.state))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    add("devices", "warn", msg);
                    None
                } else {
                    let desc = online
                        .iter()
                        .map(|d| {
                            if d.model.is_empty() {
                                d.serial.clone()
                            } else {
                                format!("{} ({})", d.serial, d.model)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    add(
                        "devices",
                        "pass",
                        format!("{} online: {desc}", online.len()),
                    );
                    if online.len() == 1 {
                        Some(online[0].serial.clone())
                    } else {
                        None
                    }
                };

                if let Some(ser) = target_serial {
                    match adb.screen_meta(&ser, 6.0) {
                        Ok(meta) => {
                            if meta.locked {
                                add(
                                    "screen_lock",
                                    "warn",
                                    format!("{ser} is locked (unlock or remove screen lock)"),
                                );
                            } else {
                                add(
                                    "screen_lock",
                                    "pass",
                                    format!("{ser} unlocked ({}x{})", meta.width, meta.height),
                                );
                            }
                        }
                        Err(e) => add("screen_lock", "warn", e.message),
                    }
                    let user = adb
                        .shell_args(&ser, &["am", "get-current-user"], 4.0, false)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let u = if !user.is_empty() && user.chars().all(|c| c.is_ascii_digit()) {
                        user
                    } else {
                        "0".to_string()
                    };
                    let ime_list = adb
                        .shell_args(&ser, &["ime", "list", "-a", "-s", "--user", &u], 5.0, false)
                        .unwrap_or_default();
                    if ime_list.lines().any(|l| l.trim() == U2_IME_ID) {
                        add("unicode_ime", "pass", format!("{U2_IME_ID} installed"));
                    } else {
                        add(
                            "unicode_ime",
                            "warn",
                            format!(
                                "{U2_IME_ID} not installed (run `phontrol setup` for emoji/Unicode typing)"
                            ),
                        );
                    }
                    if u2_ping(adb, &ser, 1.5) {
                        add(
                            "u2_server",
                            "pass",
                            "on-device JSON-RPC server running on tcp:9008".to_string(),
                        );
                    } else {
                        add(
                            "u2_server",
                            "warn",
                            "u2 server idle (starts automatically if /data/local/tmp/u2.apk exists, or run `phontrol setup`)".to_string(),
                        );
                    }
                }
            }
            Err(e) => add("devices", "fail", e.message),
        }
    }

    let (mux_ok, sim_ok, ios_devs) = list_all_ios_devices(true, 4.0);
    let phys_ios: Vec<_> = ios_devs
        .iter()
        .filter(|d| d.platform == DevicePlatform::Ios)
        .collect();
    let sim_ios: Vec<_> = ios_devs
        .iter()
        .filter(|d| d.platform == DevicePlatform::IosSim)
        .collect();
    let has_ios_online = !ios_devs.is_empty();
    if mux_ok {
        let detail = if phys_ios.is_empty() {
            "usbmuxd ready (0 physical iPhones connected)".to_string()
        } else {
            let names: Vec<String> = phys_ios
                .iter()
                .map(|d| {
                    format!(
                        "{} ({} iOS {} [{}])",
                        d.udid, d.model, d.os_version, d.backend_hint
                    )
                })
                .collect();
            format!("{} iOS device(s): {}", phys_ios.len(), names.join(", "))
        };
        add("ios_usbmuxd", "pass", detail);
        for d in &phys_ios {
            match d.developer_mode {
                Some(true) => add(
                    "ios_developer_mode",
                    "pass",
                    format!("{} Developer Mode enabled", d.udid),
                ),
                Some(false) => add(
                    "ios_developer_mode",
                    "warn",
                    format!(
                        "{} Developer Mode is OFF — enable Settings -> Privacy & Security -> Developer Mode (requires reboot) for UI tree, screenshots, and touch control",
                        d.udid
                    ),
                ),
                None => {}
            }
        }
    } else if cfg!(feature = "ios") {
        add(
            "ios_usbmuxd",
            "warn",
            "usbmuxd not reachable (install usbmuxd on Linux or Apple Devices/iTunes on Windows for iPhone support)".to_string(),
        );
    }
    if sim_ok {
        let detail = if sim_ios.is_empty() {
            "Xcode simctl ready (0 booted iOS Simulators)".to_string()
        } else {
            let names: Vec<String> = sim_ios
                .iter()
                .map(|d| format!("{} ({} iOS {})", d.udid, d.name, d.os_version))
                .collect();
            format!(
                "{} booted Simulator(s): {}",
                sim_ios.len(),
                names.join(", ")
            )
        };
        add("ios_simulator", "pass", detail);
    }

    let (backend, ocr_ok, ocr_detail) = probe_ocr_backend();
    add(
        "ocr",
        if ocr_ok { "pass" } else { "warn" },
        format!("{backend}: {ocr_detail}"),
    );

    if let Some(ff) = find_in_path("ffprobe") {
        add("ffprobe", "pass", ff);
    } else {
        add(
            "ffprobe",
            "warn",
            "ffprobe not on PATH (optional; built-in MP4 validator active)".to_string(),
        );
    }

    if has_ios_online {
        // An iOS-only host shouldn't fail doctor just because Android ADB has 0 devices or isn't installed.
        for c in &mut checks {
            if matches!(c["name"].as_str(), Some("adb" | "devices")) && c["status"] == "fail" {
                c["status"] = json!("warn");
            }
        }
    }

    let fails = checks.iter().filter(|c| c["status"] == "fail").count();
    let warns = checks.iter().filter(|c| c["status"] == "warn").count();
    json!({
        "healthy": fails == 0,
        "strict_healthy": fails == 0 && warns == 0,
        "fail_count": fails,
        "warn_count": warns,
        "checks": checks,
    })
}
