#[cfg(feature = "ios")]
use std::time::Duration;

use crate::ios::{DevicePlatform, IosDeviceInfo, compute_ios_device_key, ios_backend_hint};

#[cfg(feature = "ios")]
pub fn list_physical_ios_devices(details: bool, timeout_sec: f64) -> (bool, Vec<IosDeviceInfo>) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return (false, Vec::new());
    };
    rt.block_on(list_physical_ios_devices_async(details, timeout_sec))
}

#[cfg(not(feature = "ios"))]
pub fn list_physical_ios_devices(_details: bool, _timeout_sec: f64) -> (bool, Vec<IosDeviceInfo>) {
    (false, Vec::new())
}

#[cfg(feature = "ios")]
async fn list_physical_ios_devices_async(
    details: bool,
    timeout_sec: f64,
) -> (bool, Vec<IosDeviceInfo>) {
    use idevice::IdeviceService;
    use idevice::lockdown::LockdownClient;
    use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};

    let dur = Duration::from_secs_f64(timeout_sec.clamp(1.0, 30.0));
    let Ok(Ok(mut mux)) = tokio::time::timeout(dur, UsbmuxdConnection::default()).await else {
        return (false, Vec::new());
    };
    let Ok(Ok(raw_devs)) = tokio::time::timeout(dur, mux.get_devices()).await else {
        return (true, Vec::new());
    };

    // Prefer USB when the same UDID is visible on both USB and Wi-Fi.
    let mut by_udid: std::collections::BTreeMap<String, idevice::usbmuxd::UsbmuxdDevice> =
        std::collections::BTreeMap::new();
    for dev in raw_devs {
        match by_udid.get(&dev.udid) {
            Some(existing) if existing.connection_type == Connection::Usb => continue,
            _ => {
                by_udid.insert(dev.udid.clone(), dev);
            }
        }
    }

    let addr = UsbmuxdAddr::from_env_var().unwrap_or_default();
    let mut out = Vec::with_capacity(by_udid.len());
    for (udid, dev) in by_udid {
        let (transport, wifi_from_mux) = match &dev.connection_type {
            Connection::Usb => ("usb".to_string(), None),
            Connection::Network(ip) => ("wifi".to_string(), Some(ip.to_string())),
            Connection::Unknown(_) => ("unknown".to_string(), None),
        };
        let mut info = IosDeviceInfo {
            udid: udid.clone(),
            platform: DevicePlatform::Ios,
            state: "device".to_string(),
            transport,
            name: String::new(),
            model: String::new(),
            os_version: String::new(),
            build_version: String::new(),
            wifi_ip: wifi_from_mux,
            battery_pct: None,
            locked: None,
            lock_known: false,
            developer_mode: None,
            device_key: compute_ios_device_key(&udid, DevicePlatform::Ios),
            backend_hint: "auto".to_string(),
        };

        let provider = dev.to_provider(addr.clone(), "phontrol");
        let probe_dur = Duration::from_secs_f64(timeout_sec.clamp(1.5, 6.0));
        if let Ok(Ok(mut lc)) =
            tokio::time::timeout(probe_dur, LockdownClient::connect(&provider)).await
        {
            // Basic unauthenticated lockdown properties (always readable over USB).
            if let Ok(Ok(v)) =
                tokio::time::timeout(probe_dur, lc.get_value(Some("DeviceName"), None)).await
                && let Some(s) = v.as_string()
            {
                info.name = s.to_string();
            }
            if let Ok(Ok(v)) =
                tokio::time::timeout(probe_dur, lc.get_value(Some("ProductType"), None)).await
                && let Some(s) = v.as_string()
            {
                info.model = s.to_string();
            }
            if let Ok(Ok(v)) =
                tokio::time::timeout(probe_dur, lc.get_value(Some("ProductVersion"), None)).await
                && let Some(s) = v.as_string()
            {
                info.os_version = s.to_string();
            }
            if let Ok(Ok(v)) =
                tokio::time::timeout(probe_dur, lc.get_value(Some("BuildVersion"), None)).await
                && let Some(s) = v.as_string()
            {
                info.build_version = s.to_string();
            }

            if details {
                // Start paired TLS session if pairing record exists to read lock & battery state.
                if let Ok(Ok(pair_rec)) =
                    tokio::time::timeout(probe_dur, mux.get_pair_record(&udid)).await
                    && tokio::time::timeout(probe_dur, lc.start_session(&pair_rec))
                        .await
                        .is_ok_and(|r| r.is_ok())
                {
                    if let Ok(Ok(v)) = tokio::time::timeout(
                        probe_dur,
                        lc.get_value(Some("PasswordProtected"), None),
                    )
                    .await
                        && let Some(b) = v.as_boolean()
                    {
                        info.locked = Some(b);
                        info.lock_known = true;
                    }
                    if let Ok(Ok(v)) = tokio::time::timeout(
                        probe_dur,
                        lc.get_value(
                            Some("BatteryCurrentCapacity"),
                            Some("com.apple.mobile.battery"),
                        ),
                    )
                    .await
                        && let Some(pct) = v.as_unsigned_integer()
                    {
                        info.battery_pct = Some(pct as i64);
                    }
                    if info.wifi_ip.is_none()
                        && let Ok(Ok(v)) =
                            tokio::time::timeout(probe_dur, lc.get_value(Some("WiFiAddress"), None))
                                .await
                        && let Some(s) = v.as_string()
                        && s.parse::<std::net::Ipv4Addr>().is_ok()
                    {
                        info.wifi_ip = Some(s.to_string());
                    }
                    if let Ok(Ok(v)) = tokio::time::timeout(
                        probe_dur,
                        lc.get_value(
                            Some("DeveloperModeStatus"),
                            Some("com.apple.security.mac.amfi"),
                        ),
                    )
                    .await
                        && let Some(b) = v.as_boolean()
                    {
                        info.developer_mode = Some(b);
                    }
                }
                if info.developer_mode.is_none()
                    && let Ok(Ok(mut amfi)) = tokio::time::timeout(
                        probe_dur,
                        idevice::amfi::AmfiClient::connect(&provider),
                    )
                    .await
                    && let Ok(Ok(b)) =
                        tokio::time::timeout(probe_dur, amfi.get_developer_mode_status()).await
                {
                    info.developer_mode = Some(b);
                }
            }
        }
        info.backend_hint = ios_backend_hint(&info.os_version, DevicePlatform::Ios);
        out.push(info);
    }

    (true, out)
}

/// Discover booted macOS iOS Simulators via `xcrun simctl list devices -j`.
pub fn list_sim_devices(include_shutdown: bool) -> (bool, Vec<IosDeviceInfo>) {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = include_shutdown;
        (false, Vec::new())
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = std::process::Command::new("xcrun")
            .args(["simctl", "list", "devices", "-j"])
            .stdin(std::process::Stdio::null())
            .output()
        else {
            return (false, Vec::new());
        };
        if !out.status.success() {
            return (false, Vec::new());
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        (true, parse_simctl_devices_json(&raw, include_shutdown))
    }
}

pub fn parse_simctl_devices_json(raw: &str, include_shutdown: bool) -> Vec<IosDeviceInfo> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(devs_map) = val.get("devices").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (runtime_key, list) in devs_map {
        // Only include iOS runtimes (skip watchOS/tvOS/visionOS).
        if !runtime_key.contains("SimRuntime.iOS-") {
            continue;
        }
        let os_version = runtime_key
            .rsplit("SimRuntime.iOS-")
            .next()
            .unwrap_or("")
            .replace('-', ".");
        let Some(arr) = list.as_array() else {
            continue;
        };
        for item in arr {
            let is_avail = item["isAvailable"].as_bool().unwrap_or(true);
            if !is_avail {
                continue;
            }
            let raw_state = item["state"].as_str().unwrap_or("");
            let is_booted = raw_state.eq_ignore_ascii_case("Booted");
            if !is_booted && !include_shutdown {
                continue;
            }
            let Some(udid) = item["udid"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let name = item["name"].as_str().unwrap_or("iOS Simulator").to_string();
            let model = name.clone();
            out.push(IosDeviceInfo {
                udid: udid.to_string(),
                platform: DevicePlatform::IosSim,
                state: if is_booted {
                    "device".to_string()
                } else {
                    "offline".to_string()
                },
                transport: "simulator".to_string(),
                name,
                model,
                os_version: os_version.clone(),
                build_version: String::new(),
                wifi_ip: None,
                battery_pct: None,
                locked: Some(false),
                lock_known: is_booted,
                developer_mode: Some(true),
                device_key: compute_ios_device_key(udid, DevicePlatform::IosSim),
                backend_hint: ios_backend_hint(&os_version, DevicePlatform::IosSim),
            });
        }
    }
    out.sort_by(|a, b| a.udid.cmp(&b.udid));
    out
}

/// Discover all iOS devices (physical iPhones via usbmuxd + booted macOS Simulators).
pub fn list_all_ios_devices(details: bool, timeout_sec: f64) -> (bool, bool, Vec<IosDeviceInfo>) {
    let (mux_ok, mut devs) = list_physical_ios_devices(details, timeout_sec);
    let (sim_ok, sims) = list_sim_devices(false);
    devs.extend(sims);
    (mux_ok, sim_ok, devs)
}
