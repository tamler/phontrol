use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::str::FromStr;

use serde_json::{Value, json};

use crate::adb::{
    AdbClient, AdbDeviceInfo, RealAdb, ResolvedDevice, compute_device_key, is_tailscale_ip,
    read_validated_hardware_serial,
};
use crate::conditions::battery_status;
use crate::errors::{PhontrolError, Result};
use crate::ios::discovery::list_all_ios_devices;
use crate::ios::{DevicePlatform, IosDeviceInfo};
use crate::state::{
    AliasEntry, DeviceStateStore, load_aliases, load_aliases_with_fallback, lock_aliases,
    save_aliases, unix_secs_f64, validate_alias_name, validate_target_serial,
};

fn classify_transport(serial: &str) -> &'static str {
    if serial.starts_with("emulator-") {
        "emulator"
    } else if serial.contains(':') {
        "tcp"
    } else {
        "usb"
    }
}

fn extract_tailscale0_ipv4(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 || parts[1] != "tailscale0" {
            continue;
        }
        if let Some(inet_idx) = parts.iter().position(|&p| p == "inet")
            && let Some(cidr) = parts.get(inet_idx + 1)
        {
            let ip_str = cidr.split('/').next().unwrap_or("");
            if let Ok(ip) = Ipv4Addr::from_str(ip_str)
                && is_tailscale_ip(&ip.to_string())
            {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn extract_wlan_ipv4(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let iface = parts[1];
        if !iface.starts_with("wlan") {
            continue;
        }
        if let Some(inet_idx) = parts.iter().position(|&p| p == "inet")
            && let Some(cidr) = parts.get(inet_idx + 1)
        {
            let ip_str = cidr.split('/').next().unwrap_or("");
            if let Ok(ip) = Ipv4Addr::from_str(ip_str)
                && !ip.is_loopback()
                && !ip.is_unspecified()
            {
                return Some(ip.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AliasResolution {
    Unique(String),
    Ambiguous(Vec<String>),
    Offline,
}

/// Shared resolution logic for both execution and reporting (High #1 & High #2):
/// - If `entry.hardware_serial` is recorded, NEVER accept a reused transport (`IP:port`) whose
///   current occupant has a different hardware serial!
/// - If multiple online devices match `entry.hardware_serial`, fail closed as `Ambiguous` rather
///   than guessing between USB and TCP.
/// - If `entry.hardware_serial` is empty (explicit `--allow-offline` alias), match `entry.serial`.
fn resolve_alias_against_inventory(
    entry: &AliasEntry,
    online: &[&AdbDeviceInfo],
    hw_by_serial: &BTreeMap<String, String>,
) -> AliasResolution {
    if !entry.hardware_serial.is_empty() {
        // First check if saved serial is online AND verified to have the same hardware_serial.
        let mut matches: Vec<String> = online
            .iter()
            .filter(|d| {
                hw_by_serial
                    .get(&d.serial)
                    .is_some_and(|hw| hw == &entry.hardware_serial)
            })
            .map(|d| d.serial.clone())
            .collect();
        matches.sort();
        matches.dedup();
        return match matches.len() {
            0 => AliasResolution::Offline,
            1 => AliasResolution::Unique(matches.into_iter().next().unwrap()),
            _ => AliasResolution::Ambiguous(matches),
        };
    }

    if online.iter().any(|d| d.serial == entry.serial) {
        AliasResolution::Unique(entry.serial.clone())
    } else {
        AliasResolution::Offline
    }
}

/// Normalize selector precedence consistently (Medium #5): trim `serial_flag` FIRST, then fall back
/// to trimmed `PHONTROL_SERIAL`.
pub fn resolve_selector_string(serial_flag: Option<&str>) -> Option<String> {
    if let Some(s) = serial_flag.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    std::env::var("PHONTROL_SERIAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve a device selector (raw serial OR saved alias) against attached ADB devices.
/// - If `exact_serial_only` is true (e.g. `fleet exec` child), NEVER consult `aliases.json`.
/// - Any attached serial (in ANY ADB state: `device`, `offline`, `unauthorized`) always wins over
///   a colliding alias name (High #3).
/// - Aliases with a recorded `hardware_serial` verify hardware identity even if `entry.serial` is
///   online (High #1) and fail closed on multiple matches (High #2).
pub fn resolve_device_with_aliases_mode(
    adb: &dyn AdbClient,
    serial_flag: Option<&str>,
    state_dir: &Path,
    timeout_sec: f64,
    exact_serial_only: bool,
) -> Result<ResolvedDevice> {
    let requested = resolve_selector_string(serial_flag);
    let Some(req) = requested else {
        return adb.resolve_device(None, timeout_sec);
    };

    if exact_serial_only {
        return adb.resolve_device(Some(&req), timeout_sec);
    }

    let devices = adb.list_devices(timeout_sec)?;
    let online: Vec<&AdbDeviceInfo> = devices.iter().filter(|d| d.state == "device").collect();

    // Reserve ALL attached serials (online, offline, unauthorized) so a disconnected/unauthorized
    // physical device NEVER silently falls through to a colliding alias (High #3).
    if let Some(attached) = devices.iter().find(|d| d.serial == req) {
        if attached.state == "device" {
            return adb.resolve_device(Some(&req), timeout_sec);
        }
        return Err(PhontrolError::device(
            "device_unavailable",
            format!(
                "Requested device {req:?} is attached with state {:?} (not online).",
                attached.state
            ),
        ));
    }

    let aliases = load_aliases_with_fallback(state_dir)?;
    if let Some(entry) = aliases.get(&req) {
        let mut hw_by_serial = BTreeMap::new();
        if !entry.hardware_serial.is_empty() {
            for d in &online {
                let hw = read_validated_hardware_serial(adb, &d.serial, timeout_sec);
                if !hw.is_empty() {
                    hw_by_serial.insert(d.serial.clone(), hw);
                }
            }
        }
        match resolve_alias_against_inventory(entry, &online, &hw_by_serial) {
            AliasResolution::Unique(concrete) => {
                let resolved = adb.resolve_device(Some(&concrete), timeout_sec)?;
                // Re-verify hardware identity on final resolution (High #1).
                if !entry.hardware_serial.is_empty()
                    && resolved.hardware_serial != entry.hardware_serial
                {
                    return Err(PhontrolError::device(
                        "alias_identity_mismatch",
                        format!(
                            "Alias {req:?} expected hardware serial {:?}, but {concrete:?} reported {:?}.",
                            entry.hardware_serial, resolved.hardware_serial
                        ),
                    ));
                }
                return Ok(resolved);
            }
            AliasResolution::Ambiguous(candidates) => {
                return Err(PhontrolError::device(
                    "alias_ambiguous",
                    format!(
                        "Alias {req:?} matched multiple online transports ({}) for hardware serial {}; pass an explicit `-s <serial>`.",
                        candidates.join(", "),
                        entry.hardware_serial
                    ),
                ));
            }
            AliasResolution::Offline => {
                let attached_str = if devices.is_empty() {
                    "none".to_string()
                } else {
                    devices
                        .iter()
                        .map(|d| format!("{} ({})", d.serial, d.state))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(PhontrolError::device(
                    "device_unavailable",
                    format!(
                        "Alias {req:?} -> {:?} is not online (matching hardware_serial={:?}). Attached devices: {attached_str}.",
                        entry.serial,
                        if entry.hardware_serial.is_empty() {
                            "none"
                        } else {
                            &entry.hardware_serial
                        }
                    ),
                ));
            }
        }
    }

    // Fall back to standard device_unavailable diagnostic.
    adb.resolve_device(Some(&req), timeout_sec)
}

pub fn resolve_device_with_aliases(
    adb: &dyn AdbClient,
    serial_flag: Option<&str>,
    state_dir: &Path,
    timeout_sec: f64,
) -> Result<ResolvedDevice> {
    let exact_only = std::env::var("PHONTROL_EXACT_SERIAL")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    resolve_device_with_aliases_mode(adb, serial_flag, state_dir, timeout_sec, exact_only)
}

/// Resolve a fleet selector (serial or alias) to a concrete online serial.
pub fn resolve_selector_to_serial(
    adb: &dyn AdbClient,
    selector: &str,
    state_dir: &Path,
    timeout_sec: f64,
) -> Result<String> {
    let resolved =
        resolve_device_with_aliases_mode(adb, Some(selector), state_dir, timeout_sec, false)?;
    Ok(resolved.serial)
}

pub fn alias_set(
    adb: &dyn AdbClient,
    state_dir: &Path,
    name: &str,
    serial: &str,
    allow_offline: bool,
    lock_timeout: f64,
) -> Result<Value> {
    validate_alias_name(name)?;
    let clean_serial = serial.trim();
    validate_target_serial(clean_serial)?;

    // Perform slow ADB probes BEFORE acquiring aliases.lock (Medium #7).
    let attached = adb.list_devices(8.0);
    let probed: (bool, Option<(String, String)>) = match attached {
        Ok(devs) => {
            if devs.iter().any(|d| d.serial == name) {
                return Err(PhontrolError::validation(
                    "alias_conflicts_with_serial",
                    format!(
                        "Alias name {name:?} conflicts with an attached device serial; choose a different alias."
                    ),
                ));
            }
            let is_online = devs
                .iter()
                .any(|d| d.serial == clean_serial && d.state == "device");
            if is_online {
                let resolved = adb.resolve_device(Some(clean_serial), 8.0)?;
                (true, Some((resolved.hardware_serial, resolved.device_key)))
            } else if allow_offline {
                (false, None)
            } else {
                let detail = if devs.is_empty() {
                    "none".to_string()
                } else {
                    devs.iter()
                        .map(|d| format!("{} ({})", d.serial, d.state))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(PhontrolError::device(
                    "device_unavailable",
                    format!(
                        "Device {clean_serial:?} is not online (attached: {detail}); pass `--allow-offline` to save anyway."
                    ),
                ));
            }
        }
        Err(e) => {
            if allow_offline {
                (false, None)
            } else {
                return Err(e);
            }
        }
    };

    let _lock = lock_aliases(state_dir, lock_timeout)?;
    let mut aliases = load_aliases(state_dir)?;

    let (online, hw_serial, device_key) = match probed {
        (true, Some((hw, dk))) => (true, hw, dk),
        _ => {
            // Preserve previously verified hardware identity when refreshing the same serial
            // offline or during an ADB outage (Medium #6).
            if let Some(prev) = aliases.get(name)
                && prev.serial == clean_serial
                && !prev.hardware_serial.is_empty()
            {
                (false, prev.hardware_serial.clone(), prev.device_key.clone())
            } else {
                let (dk, _) = compute_device_key("", clean_serial);
                (false, String::new(), dk)
            }
        }
    };

    let entry = AliasEntry {
        serial: clean_serial.to_string(),
        hardware_serial: hw_serial.clone(),
        device_key: device_key.clone(),
        updated_at: unix_secs_f64(),
    };
    aliases.insert(name.to_string(), entry);
    save_aliases(state_dir, &aliases)?;

    Ok(json!({
        "alias": name,
        "serial": clean_serial,
        "hardware_serial": if hw_serial.is_empty() { Value::Null } else { json!(hw_serial) },
        "device_key": device_key,
        "online": online,
    }))
}

pub fn alias_remove(state_dir: &Path, name: &str, lock_timeout: f64) -> Result<Value> {
    validate_alias_name(name)?;
    let _lock = lock_aliases(state_dir, lock_timeout)?;
    let mut aliases = load_aliases(state_dir)?;
    let Some(removed) = aliases.remove(name) else {
        return Err(PhontrolError::validation(
            "alias_not_found",
            format!("No device alias named {name:?}."),
        ));
    };
    save_aliases(state_dir, &aliases)?;
    Ok(json!({
        "alias": name,
        "removed": true,
        "serial": removed.serial,
    }))
}

pub fn alias_list(adb: &dyn AdbClient, state_dir: &Path) -> Result<Value> {
    let aliases = load_aliases(state_dir)?;
    let (adb_available, adb_error, online_devs) = match adb.list_devices(5.0) {
        Ok(devs) => (
            true,
            None,
            devs.into_iter()
                .filter(|d| d.state == "device")
                .collect::<Vec<_>>(),
        ),
        Err(e) => (false, Some(e.message), Vec::new()),
    };

    let online_refs: Vec<&AdbDeviceInfo> = online_devs.iter().collect();
    let mut hw_by_serial: BTreeMap<String, String> = BTreeMap::new();
    let need_hw_scan = adb_available && aliases.values().any(|e| !e.hardware_serial.is_empty());
    if need_hw_scan {
        for d in &online_devs {
            let hw = read_validated_hardware_serial(adb, &d.serial, 4.0);
            if !hw.is_empty() {
                hw_by_serial.insert(d.serial.clone(), hw);
            }
        }
    }

    let mut items = Vec::with_capacity(aliases.len());
    for (name, entry) in &aliases {
        if !adb_available {
            items.push(json!({
                "alias": name,
                "serial": entry.serial,
                "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                "device_key": entry.device_key,
                "status": "unknown",
                "online": Value::Null,
                "resolved_serial": Value::Null,
                "candidates": [],
            }));
            continue;
        }
        match resolve_alias_against_inventory(entry, &online_refs, &hw_by_serial) {
            AliasResolution::Unique(rser) => {
                items.push(json!({
                    "alias": name,
                    "serial": entry.serial,
                    "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                    "device_key": entry.device_key,
                    "status": "online",
                    "online": true,
                    "resolved_serial": rser,
                    "candidates": [rser],
                }));
            }
            AliasResolution::Ambiguous(cands) => {
                items.push(json!({
                    "alias": name,
                    "serial": entry.serial,
                    "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                    "device_key": entry.device_key,
                    "status": "ambiguous",
                    "online": false,
                    "resolved_serial": Value::Null,
                    "candidates": cands,
                }));
            }
            AliasResolution::Offline => {
                items.push(json!({
                    "alias": name,
                    "serial": entry.serial,
                    "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                    "device_key": entry.device_key,
                    "status": "offline",
                    "online": false,
                    "resolved_serial": Value::Null,
                    "candidates": [],
                }));
            }
        }
    }

    Ok(json!({
        "adb_available": adb_available,
        "adb_error": adb_error,
        "count": items.len(),
        "aliases": items,
    }))
}

fn build_unambiguous_alias_map(
    aliases: &BTreeMap<String, AliasEntry>,
    online: &[&AdbDeviceInfo],
    hw_by_serial: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, Vec<String>> {
    let mut by_serial: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, entry) in aliases {
        if let Some(hw_map) = hw_by_serial {
            if let AliasResolution::Unique(ser) =
                resolve_alias_against_inventory(entry, online, hw_map)
            {
                by_serial.entry(ser).or_default().push(name.clone());
            }
        } else if entry.hardware_serial.is_empty()
            || online.iter().any(|d| d.serial == entry.serial)
        {
            // Non-details mode: attach only exact serial matches without shelling out.
            by_serial
                .entry(entry.serial.clone())
                .or_default()
                .push(name.clone());
        }
    }
    by_serial
}

pub fn enrich_device_details(
    adb: &dyn AdbClient,
    dev: &AdbDeviceInfo,
    aliases_for_row: &[String],
    timeout_sec: f64,
) -> Value {
    let transport = classify_transport(&dev.serial);
    if dev.state != "device" {
        return json!({
            "serial": dev.serial,
            "state": dev.state,
            "transport": transport,
            "model": dev.model,
            "product": dev.product,
            "device": dev.device,
            "transport_id": dev.transport_id,
            "aliases": aliases_for_row,
        });
    }

    let pto = timeout_sec.min(5.0);
    let hw = read_validated_hardware_serial(adb, &dev.serial, pto);
    let (device_key, hw_available) = compute_device_key(&hw, &dev.serial);
    let android_version = adb.getprop(&dev.serial, "ro.build.version.release", pto);
    let sdk_int = adb
        .getprop(&dev.serial, "ro.build.version.sdk", pto)
        .parse::<u32>()
        .ok();
    let manufacturer = adb.getprop(&dev.serial, "ro.product.manufacturer", pto);
    let prop_model = adb.getprop(&dev.serial, "ro.product.model", pto);
    let model = if !prop_model.is_empty() {
        prop_model
    } else {
        dev.model.clone()
    };

    let ip_raw = adb
        .shell_args(&dev.serial, &["ip", "-o", "-4", "addr", "show"], pto, false)
        .unwrap_or_default();
    let wifi_ip = extract_wlan_ipv4(&ip_raw);
    let tailscale_ip = extract_tailscale0_ipv4(&ip_raw);

    let bat = battery_status(adb, &dev.serial, pto).ok();
    let bat_pct = bat.as_ref().and_then(|b| b["level_pct"].as_i64());
    let meta = adb.screen_meta(&dev.serial, pto).ok();

    json!({
        "serial": dev.serial,
        "state": dev.state,
        "transport": transport,
        "aliases": aliases_for_row,
        "hardware_serial": if hw_available { json!(hw) } else { Value::Null },
        "hardware_id_available": hw_available,
        "device_key": device_key,
        "manufacturer": manufacturer,
        "model": model,
        "product": dev.product,
        "device": dev.device,
        "transport_id": dev.transport_id,
        "android_version": android_version,
        "sdk_int": sdk_int,
        "wifi_ip": wifi_ip,
        "tailscale_ip": tailscale_ip,
        "battery_pct": bat_pct,
        "locked": meta.as_ref().map(|m| m.locked),
        "lock_known": meta.as_ref().map(|m| m.lock_known),
        "app_pkg": meta.as_ref().map(|m| m.app_pkg.clone()),
    })
}

fn finalize_details_aliases(
    devs: &[AdbDeviceInfo],
    mut rows: Vec<Value>,
    aliases: &BTreeMap<String, AliasEntry>,
) -> Vec<Value> {
    let online: Vec<&AdbDeviceInfo> = devs.iter().filter(|d| d.state == "device").collect();
    let mut hw_by_serial = BTreeMap::new();
    for r in &rows {
        if let (Some(ser), Some(hw)) = (r["serial"].as_str(), r["hardware_serial"].as_str())
            && !hw.is_empty()
        {
            hw_by_serial.insert(ser.to_string(), hw.to_string());
        }
    }
    let resolved_map = build_unambiguous_alias_map(aliases, &online, Some(&hw_by_serial));
    for r in &mut rows {
        if let Some(ser) = r["serial"].as_str().map(ToString::to_string) {
            let bound = resolved_map.get(&ser).cloned().unwrap_or_default();
            r["aliases"] = json!(bound);
        }
    }
    rows
}

/// List attached devices; when `details == true`, enriches every online device with stable
/// hardware identity, Android version, network IPs, battery, lock state, and unambiguous aliases.
pub fn list_devices_report(
    adb: &dyn AdbClient,
    state_dir: &Path,
    details: bool,
    timeout_sec: f64,
) -> Result<Value> {
    let devs = adb.list_devices(timeout_sec)?;
    let aliases = load_aliases_with_fallback(state_dir)?;
    let online: Vec<&AdbDeviceInfo> = devs.iter().filter(|d| d.state == "device").collect();
    let items: Vec<Value> = if details {
        let raw_rows: Vec<Value> = devs
            .iter()
            .map(|d| enrich_device_details(adb, d, &[], timeout_sec))
            .collect();
        finalize_details_aliases(&devs, raw_rows, &aliases)
    } else {
        let map = build_unambiguous_alias_map(&aliases, &online, None);
        devs.iter()
            .map(|d| {
                let matched = map.get(&d.serial).cloned().unwrap_or_default();
                let mut obj = json!(d);
                if let Some(m) = obj.as_object_mut() {
                    m.insert("transport".into(), json!(classify_transport(&d.serial)));
                    m.insert("aliases".into(), json!(matched));
                }
                obj
            })
            .collect()
    };
    Ok(json!({
        "details": details,
        "count": items.len(),
        "devices": items,
    }))
}

/// Parallel version for `RealAdb` so `phontrol devices --details` stays fast across multi-phone fleets
/// without double-enumerating on 0 or 1 devices (Low #2).
pub fn list_devices_report_parallel(
    adb: &RealAdb,
    state_dir: &Path,
    details: bool,
    timeout_sec: f64,
) -> Result<Value> {
    if !details {
        return list_devices_report(adb, state_dir, false, timeout_sec);
    }
    let devs = adb.list_devices(timeout_sec)?;
    let aliases = load_aliases_with_fallback(state_dir)?;
    let n = devs.len();
    let raw_rows: Vec<Value> = if n <= 1 {
        devs.iter()
            .map(|d| enrich_device_details(adb, d, &[], timeout_sec))
            .collect()
    } else {
        let workers = n.min(8);
        let next_idx = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let out: std::sync::Arc<std::sync::Mutex<Vec<Option<Value>>>> =
            std::sync::Arc::new(std::sync::Mutex::new((0..n).map(|_| None).collect()));

        std::thread::scope(|scope| {
            for _ in 0..workers {
                let next_c = next_idx.clone();
                let out_c = out.clone();
                let devs_ref = &devs;
                scope.spawn(move || {
                    loop {
                        let idx = {
                            let mut g = next_c.lock().unwrap();
                            if *g >= n {
                                break;
                            }
                            let i = *g;
                            *g += 1;
                            i
                        };
                        let val = enrich_device_details(adb, &devs_ref[idx], &[], timeout_sec);
                        out_c.lock().unwrap()[idx] = Some(val);
                    }
                });
            }
        });

        std::sync::Arc::try_unwrap(out)
            .ok()
            .unwrap()
            .into_inner()
            .unwrap()
            .into_iter()
            .map(Option::unwrap)
            .collect()
    };

    let items = finalize_details_aliases(&devs, raw_rows, &aliases);
    Ok(json!({
        "details": true,
        "count": items.len(),
        "devices": items,
    }))
}

pub enum TargetDevice {
    Android(Box<(RealAdb, ResolvedDevice, DeviceStateStore)>),
    #[cfg(feature = "ios")]
    Ios(Box<crate::ios::driver::IosDriver>),
}

impl TargetDevice {
    pub fn serial(&self) -> &str {
        match self {
            Self::Android(a) => &a.1.serial,
            #[cfg(feature = "ios")]
            Self::Ios(i) => i.serial(),
        }
    }

    pub fn platform(&self) -> DevicePlatform {
        match self {
            Self::Android(_) => DevicePlatform::Android,
            #[cfg(feature = "ios")]
            Self::Ios(i) => i.info.platform,
        }
    }
}

fn ios_info_to_json(d: &IosDeviceInfo, details: bool, matched_aliases: &[String]) -> Value {
    if details {
        json!({
            "serial": d.udid,
            "platform": d.platform.as_str(),
            "state": d.state,
            "transport": d.transport,
            "backend": d.backend_hint,
            "hardware_serial": d.udid,
            "device_key": d.device_key,
            "name": d.name,
            "model": d.model,
            "manufacturer": "Apple",
            "os_version": d.os_version,
            "build_version": d.build_version,
            "wifi_ip": d.wifi_ip,
            "battery_pct": d.battery_pct,
            "locked": d.locked,
            "lock_known": d.lock_known,
            "developer_mode": d.developer_mode,
            "aliases": matched_aliases,
        })
    } else {
        json!({
            "serial": d.udid,
            "platform": d.platform.as_str(),
            "state": d.state,
            "transport": d.transport,
            "backend": d.backend_hint,
            "name": d.name,
            "model": d.model,
            "os_version": d.os_version,
            "aliases": matched_aliases,
        })
    }
}

/// Unified multi-platform device inventory (Android via ADB + physical iPhones via usbmuxd +
/// booted macOS iOS Simulators). Never fails if ADB is missing when iOS devices exist.
pub fn list_all_devices_report(
    state_dir: &Path,
    details: bool,
    timeout_sec: f64,
    platform_filter: Option<DevicePlatform>,
) -> Result<Value> {
    let aliases = load_aliases_with_fallback(state_dir)?;
    let mut combined: Vec<Value> = Vec::new();
    let mut adb_available = false;

    if (platform_filter.is_none() || platform_filter == Some(DevicePlatform::Android))
        && let Ok(adb) = RealAdb::new()
        && let Ok(rep) = list_devices_report_parallel(&adb, state_dir, details, timeout_sec)
    {
        adb_available = true;
        if let Some(arr) = rep["devices"].as_array() {
            for item in arr {
                let mut cloned = item.clone();
                if let Some(m) = cloned.as_object_mut() {
                    m.insert("platform".into(), json!("android"));
                }
                combined.push(cloned);
            }
        }
    }

    let mut usbmuxd_available = false;
    let mut simctl_available = false;
    if platform_filter != Some(DevicePlatform::Android) {
        let (mux_ok, sim_ok, ios_devs) = list_all_ios_devices(details, timeout_sec.min(5.0));
        usbmuxd_available = mux_ok;
        simctl_available = sim_ok;
        for d in ios_devs {
            if let Some(pf) = platform_filter
                && d.platform != pf
            {
                continue;
            }
            let matched: Vec<String> = aliases
                .iter()
                .filter(|(_, e)| {
                    e.serial == d.udid
                        || (!e.hardware_serial.is_empty() && e.hardware_serial == d.udid)
                })
                .map(|(k, _)| k.clone())
                .collect();
            combined.push(ios_info_to_json(&d, details, &matched));
        }
    }

    Ok(json!({
        "details": details,
        "count": combined.len(),
        "adb_available": adb_available,
        "usbmuxd_available": usbmuxd_available,
        "simctl_available": simctl_available,
        "devices": combined,
    }))
}

/// Unified multi-platform selector (`-s/--serial` > `PHONTROL_SERIAL`, `--platform` > `PHONTROL_PLATFORM`,
/// and local aliases) routing transparently to Android, physical iOS, or iOS Simulator.
pub fn resolve_target_device(
    serial_flag: Option<&str>,
    platform_flag: Option<DevicePlatform>,
    state_dir: &Path,
    timeout_sec: f64,
) -> Result<TargetDevice> {
    let selector = resolve_selector_string(serial_flag);
    let eff_platform = platform_flag.or_else(|| {
        std::env::var("PHONTROL_PLATFORM")
            .ok()
            .and_then(|s| DevicePlatform::parse(&s))
    });
    let aliases = load_aliases_with_fallback(state_dir)?;
    let exact_serial_only = std::env::var("PHONTROL_EXACT_SERIAL")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));

    // Gather Android candidates (if allowed by platform filter)
    let adb_opt = if eff_platform.is_none() || eff_platform == Some(DevicePlatform::Android) {
        RealAdb::new().ok()
    } else {
        None
    };
    let android_devs: Vec<AdbDeviceInfo> = adb_opt
        .as_ref()
        .and_then(|adb| adb.list_devices(timeout_sec.min(5.0)).ok())
        .unwrap_or_default();
    let android_online: Vec<&AdbDeviceInfo> = android_devs
        .iter()
        .filter(|d| d.state == "device")
        .collect();

    // Gather iOS / Simulator candidates (if allowed by platform filter)
    let ios_devs: Vec<IosDeviceInfo> = if eff_platform != Some(DevicePlatform::Android) {
        let (_, _, all) = list_all_ios_devices(false, timeout_sec.min(5.0));
        all.into_iter()
            .filter(|d| eff_platform.is_none() || Some(d.platform) == eff_platform)
            .collect()
    } else {
        Vec::new()
    };

    if let Some(ref sel) = selector {
        // 1. Direct match on an attached Android serial (wins over aliases)
        if android_devs.iter().any(|d| d.serial == *sel) {
            let adb = adb_opt.unwrap();
            let dev = resolve_device_with_aliases_mode(
                &adb,
                Some(sel),
                state_dir,
                timeout_sec,
                exact_serial_only,
            )?;
            let store = DeviceStateStore::new(state_dir.to_path_buf(), &dev.device_key)?;
            return Ok(TargetDevice::Android(Box::new((adb, dev, store))));
        }

        // 2. Direct match on an iOS / Simulator UDID
        #[cfg(feature = "ios")]
        if let Some(ios_dev) = ios_devs.iter().find(|d| d.udid == *sel).cloned() {
            let drv = crate::ios::driver::IosDriver::new(ios_dev, state_dir.to_path_buf())?;
            return Ok(TargetDevice::Ios(Box::new(drv)));
        }

        // 3. Alias lookup (check iOS/Sim match first if entry points to an iOS UDID, else Android)
        if !exact_serial_only && let Some(_entry) = aliases.get(sel) {
            #[cfg(feature = "ios")]
            if let Some(ios_dev) = ios_devs
                .iter()
                .find(|d| {
                    d.udid == _entry.serial
                        || (!_entry.hardware_serial.is_empty() && d.udid == _entry.hardware_serial)
                })
                .cloned()
            {
                let drv = crate::ios::driver::IosDriver::new(ios_dev, state_dir.to_path_buf())?;
                return Ok(TargetDevice::Ios(Box::new(drv)));
            }
            if let Some(adb) = adb_opt {
                let dev = resolve_device_with_aliases_mode(
                    &adb,
                    Some(sel),
                    state_dir,
                    timeout_sec,
                    false,
                )?;
                let store = DeviceStateStore::new(state_dir.to_path_buf(), &dev.device_key)?;
                return Ok(TargetDevice::Android(Box::new((adb, dev, store))));
            }
        }

        let mut attached = Vec::new();
        for d in &android_devs {
            attached.push(format!("{} [android:{}]", d.serial, d.state));
        }
        for d in &ios_devs {
            attached.push(format!("{} [{}:{}]", d.udid, d.platform.as_str(), d.name));
        }
        let detail = if attached.is_empty() {
            "none".to_string()
        } else {
            attached.join(", ")
        };
        return Err(PhontrolError::device(
            "device_unavailable",
            format!("Requested device {sel:?} is not online. Attached devices: {detail}."),
        ));
    }

    // No explicit selector: auto-pick if exactly 1 device is online across allowed platforms.
    let total_online = android_online.len() + ios_devs.len();
    if total_online == 0 {
        return Err(PhontrolError::device(
            "device_unavailable",
            "No online Android or iOS devices found. Connect a phone via USB/Wi-Fi or boot an iOS Simulator.",
        ));
    }
    if total_online > 1 {
        let mut choices = Vec::new();
        for d in &android_online {
            let lbl = if !d.model.is_empty() {
                &d.model
            } else {
                "Android"
            };
            choices.push(format!("{} [android: {lbl}]", d.serial));
        }
        for d in &ios_devs {
            let lbl = if !d.name.is_empty() {
                &d.name
            } else {
                &d.model
            };
            choices.push(format!("{} [{}: {lbl}]", d.udid, d.platform.as_str()));
        }
        return Err(PhontrolError::device(
            "device_ambiguous",
            format!(
                "Multiple devices connected; pass -s/--serial, --platform, or set PHONTROL_SERIAL: {}",
                choices.join(", ")
            ),
        ));
    }

    if android_online.len() == 1 {
        let adb = adb_opt.unwrap();
        let dev = adb.resolve_device(Some(&android_online[0].serial), timeout_sec)?;
        let store = DeviceStateStore::new(state_dir.to_path_buf(), &dev.device_key)?;
        return Ok(TargetDevice::Android(Box::new((adb, dev, store))));
    }

    #[cfg(feature = "ios")]
    {
        let ios_dev = ios_devs.into_iter().next().unwrap();
        let drv = crate::ios::driver::IosDriver::new(ios_dev, state_dir.to_path_buf())?;
        Ok(TargetDevice::Ios(Box::new(drv)))
    }
    #[cfg(not(feature = "ios"))]
    Err(PhontrolError::device(
        "ios_disabled",
        "iOS support was disabled at compile time (`--no-default-features`). Rebuild with `--features ios`.",
    ))
}

/// Multi-platform `alias set` supporting Android serials, physical iPhone UDIDs, and iOS Simulator UDIDs.
pub fn alias_set_multi(
    state_dir: &Path,
    name: &str,
    target_serial: &str,
    allow_offline: bool,
    lock_timeout: f64,
) -> Result<Value> {
    validate_alias_name(name)?;
    validate_target_serial(target_serial)?;

    // Check if target is an online physical iPhone or booted Simulator first.
    let (_, _, ios_devs) = list_all_ios_devices(false, 5.0);
    if let Some(ios_dev) = ios_devs.iter().find(|d| d.udid == target_serial) {
        if ios_devs.iter().any(|d| d.udid == name) {
            return Err(PhontrolError::validation(
                "alias_conflicts_with_serial",
                format!(
                    "Alias {name:?} matches an attached iOS device UDID; pick a distinct name."
                ),
            ));
        }
        let _guard = lock_aliases(state_dir, lock_timeout)?;
        let mut aliases = load_aliases(state_dir)?;
        let entry = AliasEntry {
            serial: ios_dev.udid.clone(),
            hardware_serial: ios_dev.udid.clone(),
            device_key: ios_dev.device_key.clone(),
            updated_at: unix_secs_f64(),
        };
        aliases.insert(name.to_string(), entry.clone());
        save_aliases(state_dir, &aliases)?;
        return Ok(json!({
            "alias": name,
            "serial": entry.serial,
            "hardware_serial": entry.hardware_serial,
            "device_key": entry.device_key,
            "platform": ios_dev.platform.as_str(),
            "online": true,
        }));
    }

    if let Ok(adb) = RealAdb::new() {
        return alias_set(
            &adb,
            state_dir,
            name,
            target_serial,
            allow_offline,
            lock_timeout,
        );
    }

    if !allow_offline {
        return Err(PhontrolError::device(
            "device_unavailable",
            format!(
                "Device {target_serial:?} is not online (pass --allow-offline to save anyway)."
            ),
        ));
    }
    let _guard = lock_aliases(state_dir, lock_timeout)?;
    let mut aliases = load_aliases(state_dir)?;
    let entry = AliasEntry {
        serial: target_serial.to_string(),
        hardware_serial: String::new(),
        device_key: compute_device_key("", target_serial).0,
        updated_at: unix_secs_f64(),
    };
    aliases.insert(name.to_string(), entry.clone());
    save_aliases(state_dir, &aliases)?;
    Ok(json!({
        "alias": name,
        "serial": entry.serial,
        "hardware_serial": Value::Null,
        "device_key": entry.device_key,
        "online": false,
    }))
}

/// Multi-platform `alias list` checking both Android (ADB) and iOS/Simulator (usbmuxd/simctl).
pub fn alias_list_multi(state_dir: &Path) -> Result<Value> {
    let aliases = load_aliases(state_dir)?;
    let (adb_available, adb_error, android_online, hw_by_serial) = match RealAdb::new() {
        Ok(adb) => match adb.list_devices(5.0) {
            Ok(devs) => {
                let online: Vec<AdbDeviceInfo> =
                    devs.into_iter().filter(|d| d.state == "device").collect();
                let mut hw = BTreeMap::new();
                if aliases.values().any(|e| !e.hardware_serial.is_empty()) {
                    for d in &online {
                        let s = read_validated_hardware_serial(&adb, &d.serial, 4.0);
                        if !s.is_empty() {
                            hw.insert(d.serial.clone(), s);
                        }
                    }
                }
                (true, None, online, hw)
            }
            Err(e) => (false, Some(e.message), Vec::new(), BTreeMap::new()),
        },
        Err(e) => (false, Some(e.message), Vec::new(), BTreeMap::new()),
    };

    let (usbmuxd_available, simctl_available, ios_devs) = list_all_ios_devices(false, 4.0);
    let android_refs: Vec<&AdbDeviceInfo> = android_online.iter().collect();

    let mut items = Vec::with_capacity(aliases.len());
    for (name, entry) in &aliases {
        if let Some(ios_dev) = ios_devs.iter().find(|d| {
            d.udid == entry.serial
                || (!entry.hardware_serial.is_empty() && d.udid == entry.hardware_serial)
        }) {
            items.push(json!({
                "alias": name,
                "serial": entry.serial,
                "platform": ios_dev.platform.as_str(),
                "hardware_serial": ios_dev.udid,
                "device_key": entry.device_key,
                "status": "online",
                "online": true,
                "resolved_serial": ios_dev.udid,
                "candidates": [ios_dev.udid],
            }));
            continue;
        }
        let is_ios_key =
            entry.device_key.starts_with("ios_") || entry.device_key.starts_with("sim_");
        if is_ios_key {
            let prov_ok = (entry.device_key.starts_with("ios_") && usbmuxd_available)
                || (entry.device_key.starts_with("sim_") && simctl_available);
            items.push(json!({
                "alias": name,
                "serial": entry.serial,
                "platform": if entry.device_key.starts_with("sim_") { "ios-sim" } else { "ios" },
                "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                "device_key": entry.device_key,
                "status": if prov_ok { "offline" } else { "unknown" },
                "online": if prov_ok { json!(false) } else { Value::Null },
                "resolved_serial": Value::Null,
                "candidates": [],
            }));
            continue;
        }
        if !adb_available {
            items.push(json!({
                "alias": name,
                "serial": entry.serial,
                "platform": "android",
                "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                "device_key": entry.device_key,
                "status": "unknown",
                "online": Value::Null,
                "resolved_serial": Value::Null,
                "candidates": [],
            }));
            continue;
        }
        match resolve_alias_against_inventory(entry, &android_refs, &hw_by_serial) {
            AliasResolution::Unique(rser) => {
                items.push(json!({
                    "alias": name,
                    "serial": entry.serial,
                    "platform": "android",
                    "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                    "device_key": entry.device_key,
                    "status": "online",
                    "online": true,
                    "resolved_serial": rser,
                    "candidates": [rser],
                }));
            }
            AliasResolution::Ambiguous(cands) => {
                items.push(json!({
                    "alias": name,
                    "serial": entry.serial,
                    "platform": "android",
                    "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                    "device_key": entry.device_key,
                    "status": "ambiguous",
                    "online": false,
                    "resolved_serial": Value::Null,
                    "candidates": cands,
                }));
            }
            AliasResolution::Offline => {
                items.push(json!({
                    "alias": name,
                    "serial": entry.serial,
                    "platform": "android",
                    "hardware_serial": if entry.hardware_serial.is_empty() { Value::Null } else { json!(entry.hardware_serial) },
                    "device_key": entry.device_key,
                    "status": "offline",
                    "online": false,
                    "resolved_serial": Value::Null,
                    "candidates": [],
                }));
            }
        }
    }

    Ok(json!({
        "adb_available": adb_available,
        "adb_error": adb_error,
        "usbmuxd_available": usbmuxd_available,
        "simctl_available": simctl_available,
        "count": items.len(),
        "aliases": items,
    }))
}
