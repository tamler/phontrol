use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::adb::AdbClient;
use crate::errors::{PhontrolError, Result};

pub const NET_MODES: &[&str] = &[
    "wifi-on", "wifi-off", "data-on", "data-off", "offline", "online", "reset",
];

pub fn battery_status_code(name: &str) -> Option<u8> {
    match name {
        "charging" => Some(2),
        "discharging" => Some(3),
        "not-charging" => Some(4),
        "full" => Some(5),
        _ => None,
    }
}

fn battery_status_name(code: u8) -> &'static str {
    match code {
        2 => "charging",
        3 => "discharging",
        4 => "not-charging",
        5 => "full",
        _ => "unknown",
    }
}

pub fn is_wireless_serial(serial: &str) -> bool {
    let low = serial.to_lowercase();
    serial.contains(':')
        || low.contains("._adb-tls-")
        || low.ends_with("._tcp")
        || low.starts_with("adb-")
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VpnStatus {
    pub active: bool,
    pub pkg: Option<String>,
    pub session: Option<String>,
    pub region: Option<String>,
    pub interface: Option<String>,
}

/// Parse Android `dumpsys vpn_management` and `ip -o -f inet addr show` output into structured VPN state.
pub fn parse_android_vpn_status(vpn_dump: &str, ip_addr_out: &str) -> VpnStatus {
    static PKG_RE: OnceLock<Regex> = OnceLock::new();
    static SESSION_RE: OnceLock<Regex> = OnceLock::new();
    let pkg_re =
        PKG_RE.get_or_init(|| Regex::new(r"(?m)^\s*Active package name:\s*(\S+)").unwrap());
    let session_re = SESSION_RE.get_or_init(|| Regex::new(r"sessionId=([^,}\r\n]+)").unwrap());

    let raw_pkg = pkg_re
        .captures(vpn_dump)
        .map(|c| c[1].trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null") && s != "[Legacy");
    // Handle "[Legacy VPN]" (split across whitespace by \S+ -> "[Legacy")
    let pkg = raw_pkg.filter(|s| !s.starts_with('['));

    let session = session_re
        .captures(vpn_dump)
        .map(|c| c[1].trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"));

    let has_vpn_caps =
        vpn_dump.contains("VpnTransportInfo{") || vpn_dump.contains("Transports: VPN");

    // Extract active tunnel interface (tun*, wg*, ppp*) with an IPv4 address.
    // Prefer the highest-numbered tun/wg interface (e.g., tun2 over stale tun0).
    let mut vpn_iface: Option<String> = None;
    for line in ip_addr_out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let iface = parts[1].trim_end_matches(':');
        let is_tunnel = iface.starts_with("tun")
            || iface.starts_with("wg")
            || iface.starts_with("ppp")
            || (iface == "tailscale0" && pkg.as_deref() == Some("com.tailscale.ipn"));
        if is_tunnel && parts.contains(&"inet") {
            vpn_iface = Some(iface.to_string());
        }
    }

    let active = if pkg.is_some() {
        has_vpn_caps || vpn_iface.is_some()
    } else {
        vpn_iface.is_some()
    };

    let region = session.clone();
    VpnStatus {
        active,
        pkg: if active { pkg } else { None },
        session: if active { session } else { None },
        region: if active { region } else { None },
        interface: if active { vpn_iface } else { None },
    }
}

fn extract_wlan_ip_from_ip_addr(ip_out: &str) -> Option<String> {
    static IP_RE: OnceLock<Regex> = OnceLock::new();
    let ip_re = IP_RE.get_or_init(|| Regex::new(r"inet\s+(\d+\.\d+\.\d+\.\d+)/").unwrap());
    for line in ip_out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4
            && parts[1].trim_end_matches(':').starts_with("wlan")
            && let Some(c) = ip_re.captures(line)
        {
            return Some(c[1].to_string());
        }
    }
    // Fallback if caller passed output of `ip -f inet addr show wlan0` (non-oneline format).
    if ip_out.contains("wlan") || !ip_out.contains("lo") {
        return ip_re.captures(ip_out).map(|c| c[1].to_string());
    }
    None
}

pub fn net_status(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> Result<Value> {
    let ap = adb
        .shell_args(
            serial,
            &["settings", "get", "global", "airplane_mode_on"],
            timeout_sec,
            false,
        )?
        .trim()
        .to_string();
    let wifi = adb
        .shell_args(
            serial,
            &["settings", "get", "global", "wifi_on"],
            timeout_sec,
            false,
        )?
        .trim()
        .to_string();
    let data = adb
        .shell_args(
            serial,
            &["settings", "get", "global", "mobile_data"],
            timeout_sec,
            false,
        )?
        .trim()
        .to_string();
    let ip_all = adb
        .shell_args(
            serial,
            &["ip", "-o", "-f", "inet", "addr", "show"],
            timeout_sec,
            false,
        )
        .unwrap_or_default();
    let wifi_ip = extract_wlan_ip_from_ip_addr(&ip_all).or_else(|| {
        let fallback = adb
            .shell_args(
                serial,
                &["ip", "-f", "inet", "addr", "show", "wlan0"],
                timeout_sec,
                false,
            )
            .unwrap_or_default();
        extract_wlan_ip_from_ip_addr(&fallback)
    });
    let vpn_dump = adb
        .shell_args(serial, &["dumpsys", "vpn_management"], timeout_sec, false)
        .unwrap_or_default();
    let vpn = parse_android_vpn_status(&vpn_dump, &ip_all);

    Ok(json!({
        "platform": "android",
        "airplane_mode": ap == "1",
        "wifi_enabled": wifi == "1" || wifi == "2",
        "mobile_data_enabled": data == "1",
        "wifi_ip": wifi_ip,
        "vpn_active": vpn.active,
        "vpn_pkg": vpn.pkg,
        "vpn_session": vpn.session,
        "vpn_region": vpn.region,
        "vpn_interface": vpn.interface,
        "raw": { "airplane_mode_on": ap, "wifi_on": wifi, "mobile_data": data },
    }))
}

pub fn net_set(
    adb: &dyn AdbClient,
    serial: &str,
    mode: &str,
    force: bool,
    timeout_sec: f64,
) -> Result<Value> {
    let cleaned = mode.trim().to_lowercase();
    if !NET_MODES.contains(&cleaned.as_str()) {
        return Err(PhontrolError::validation(
            "invalid_net_mode",
            format!(
                "Invalid net mode {mode:?}; expected one of {}.",
                NET_MODES.join(", ")
            ),
        ));
    }
    if is_wireless_serial(serial) && matches!(cleaned.as_str(), "wifi-off" | "offline") && !force {
        return Err(PhontrolError::validation(
            "wifi_adb_guard",
            format!(
                "Refusing to run net {cleaned:?} over wireless ADB ({serial}) because it will drop your ADB connection. Pass --force to override."
            ),
        ));
    }

    let mut commands = Vec::new();
    match cleaned.as_str() {
        "wifi-on" => {
            adb.shell_args(serial, &["svc", "wifi", "enable"], timeout_sec, true)?;
            commands.push("svc wifi enable");
        }
        "wifi-off" => {
            adb.shell_args(serial, &["svc", "wifi", "disable"], timeout_sec, true)?;
            commands.push("svc wifi disable");
        }
        "data-on" => {
            adb.shell_args(serial, &["svc", "data", "enable"], timeout_sec, true)?;
            commands.push("svc data enable");
        }
        "data-off" => {
            adb.shell_args(serial, &["svc", "data", "disable"], timeout_sec, true)?;
            commands.push("svc data disable");
        }
        "offline" => {
            let ap_out = adb
                .shell_args(
                    serial,
                    &["cmd", "connectivity", "airplane-mode", "enable"],
                    timeout_sec,
                    false,
                )?
                .to_lowercase();
            if !ap_out.contains("unknown")
                && !ap_out.contains("error")
                && !ap_out.contains("not found")
            {
                commands.push("cmd connectivity airplane-mode enable");
            }
            let _ = adb.shell_args(serial, &["svc", "wifi", "disable"], timeout_sec, false);
            let _ = adb.shell_args(serial, &["svc", "data", "disable"], timeout_sec, false);
            commands.push("svc wifi disable");
            commands.push("svc data disable");
        }
        "online" | "reset" => {
            let _ = adb.shell_args(
                serial,
                &["cmd", "connectivity", "airplane-mode", "disable"],
                timeout_sec,
                false,
            );
            let _ = adb.shell_args(serial, &["svc", "wifi", "enable"], timeout_sec, false);
            let _ = adb.shell_args(serial, &["svc", "data", "enable"], timeout_sec, false);
            commands.push("cmd connectivity airplane-mode disable");
            commands.push("svc wifi enable");
            commands.push("svc data enable");
        }
        _ => {}
    }

    let status = net_status(adb, serial, timeout_sec)?;
    Ok(json!({
        "mode": cleaned,
        "commands": commands,
        "status": status,
    }))
}

pub fn parse_battery_dumpsys(raw: &str) -> Value {
    let find_int = |pat: &str| -> Option<i64> {
        Regex::new(pat)
            .ok()?
            .captures(raw)?
            .get(1)?
            .as_str()
            .parse()
            .ok()
    };
    let find_bool = |pat: &str| -> Option<bool> {
        Some(Regex::new(pat).ok()?.captures(raw)?.get(1)?.as_str() == "true")
    };
    let status_code = find_int(r"status:\s*(\d+)").map(|v| v as u8);
    let temp_c =
        find_int(r"temperature:\s*(-?\d+)").map(|t| (t as f64 / 10.0 * 10.0).round() / 10.0);
    json!({
        "level_pct": find_int(r"level:\s*(\d+)"),
        "scale": find_int(r"scale:\s*(\d+)"),
        "status_code": status_code,
        "status": status_code.map(battery_status_name).unwrap_or("unknown"),
        "temp_c": temp_c,
        "ac_powered": find_bool(r"AC powered:\s*(true|false)"),
        "usb_powered": find_bool(r"USB powered:\s*(true|false)"),
        "wireless_powered": find_bool(r"Wireless powered:\s*(true|false)"),
        "present": find_bool(r"present:\s*(true|false)"),
    })
}

pub fn battery_status(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> Result<Value> {
    let raw = adb.shell_args(serial, &["dumpsys", "battery"], timeout_sec, true)?;
    Ok(parse_battery_dumpsys(&raw))
}

pub fn battery_set(
    adb: &dyn AdbClient,
    serial: &str,
    level: Option<u8>,
    status: Option<&str>,
    unplug: bool,
    timeout_sec: f64,
) -> Result<Value> {
    if level.is_none() && status.is_none() && !unplug {
        return Err(PhontrolError::validation(
            "missing_battery_option",
            "Specify at least one of --level, --status, or --unplug (or use `battery reset`).",
        ));
    }
    if let Some(l) = level
        && l > 100
    {
        return Err(PhontrolError::validation(
            "invalid_battery_level",
            format!("--level must be between 0 and 100, got {l}."),
        ));
    }
    let code = if let Some(s) = status {
        let cleaned = s.trim().to_lowercase();
        Some(battery_status_code(&cleaned).ok_or_else(|| {
            PhontrolError::validation(
                "invalid_battery_status",
                format!(
                    "Invalid --status {s:?}; expected charging, discharging, not-charging, or full."
                ),
            )
        })?)
    } else {
        None
    };

    if unplug {
        adb.shell_args(serial, &["dumpsys", "battery", "unplug"], timeout_sec, true)?;
    }
    if let Some(l) = level {
        let ls = l.to_string();
        adb.shell_args(
            serial,
            &["dumpsys", "battery", "set", "level", &ls],
            timeout_sec,
            true,
        )?;
    }
    if let Some(c) = code {
        let cs = c.to_string();
        adb.shell_args(
            serial,
            &["dumpsys", "battery", "set", "status", &cs],
            timeout_sec,
            true,
        )?;
    }

    let bat = battery_status(adb, serial, timeout_sec)?;
    Ok(json!({
        "mocked": true,
        "requested": { "level": level, "status": status, "unplug": unplug },
        "battery": bat,
    }))
}

pub fn battery_reset(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> Result<Value> {
    adb.shell_args(serial, &["dumpsys", "battery", "reset"], timeout_sec, true)?;
    let bat = battery_status(adb, serial, timeout_sec)?;
    Ok(json!({ "reset": true, "battery": bat }))
}
