use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::errors::{PhontrolError, Result};

pub const PLACEHOLDER_SERIALS: &[&str] = &[
    "",
    "unknown",
    "0123456789abcdef",
    "1234567890abcdef",
    "0000000000000000",
    "emulator",
    "default",
    "none",
    "null",
];

pub fn is_placeholder_serial(raw: &str) -> bool {
    let cleaned = raw.trim();
    cleaned.is_empty() || PLACEHOLDER_SERIALS.contains(&cleaned.to_ascii_lowercase().as_str())
}

pub fn read_validated_hardware_serial<A: AdbClient + ?Sized>(
    adb: &A,
    serial: &str,
    timeout_sec: f64,
) -> String {
    let prop_to = timeout_sec.min(5.0);
    let primary = adb.getprop(serial, "ro.serialno", prop_to);
    let p_clean = primary.trim();
    if !is_placeholder_serial(p_clean) {
        return p_clean.to_string();
    }
    let fallback = adb.getprop(serial, "ro.boot.serialno", prop_to);
    let f_clean = fallback.trim();
    if !is_placeholder_serial(f_clean) {
        return f_clean.to_string();
    }
    String::new()
}

pub fn stayon_to_raw(mode: &str) -> Option<&'static str> {
    match mode {
        "off" => Some("0"),
        "ac" => Some("1"),
        "usb" => Some("2"),
        "wireless" => Some("4"),
        "true" => Some("7"),
        _ => None,
    }
}

pub fn stayon_from_raw(raw: &str) -> String {
    match raw {
        "0" => "off".to_string(),
        "1" => "ac".to_string(),
        "2" => "usb".to_string(),
        "4" => "wireless".to_string(),
        "7" => "true".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbEndpoint {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdbDeviceInfo {
    pub serial: String,
    pub state: String,
    pub model: String,
    pub product: String,
    pub device: String,
    pub transport_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedDevice {
    pub serial: String,
    pub device_key: String,
    pub hardware_serial: String,
    pub hardware_id_available: bool,
    pub endpoint: AdbEndpoint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenMeta {
    pub width: i32,
    pub height: i32,
    pub physical_width: i32,
    pub physical_height: i32,
    pub rotation: i32,
    pub app_pkg: String,
    pub focus_window: String,
    pub awake: bool,
    pub locked: bool,
    #[serde(default)]
    pub lock_known: bool,
}

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub stdout: String,
    pub stderr: String,
    pub returncode: i32,
}

pub fn resolve_adb_endpoint() -> Result<AdbEndpoint> {
    if let Ok(sock) = std::env::var("ADB_SERVER_SOCKET") {
        let sock = sock.trim();
        if !sock.is_empty() {
            if let Some(rest) = sock.strip_prefix("tcp:") {
                let Some((host_raw, port_raw)) = rest.rsplit_once(':') else {
                    return Err(PhontrolError::validation(
                        "invalid_adb_socket",
                        format!("Invalid ADB_SERVER_SOCKET (expected tcp:<host>:<port>): {sock:?}"),
                    ));
                };
                let port: u16 = port_raw.parse().map_err(|_| {
                    PhontrolError::validation(
                        "invalid_adb_socket",
                        format!("Invalid port in ADB_SERVER_SOCKET: {sock:?}"),
                    )
                })?;
                if port == 0 {
                    return Err(PhontrolError::validation(
                        "invalid_adb_socket",
                        format!("Invalid port in ADB_SERVER_SOCKET: {sock:?}"),
                    ));
                }
                let host = if host_raw.is_empty() {
                    "127.0.0.1".to_string()
                } else {
                    host_raw.trim_matches(|c| c == '[' || c == ']').to_string()
                };
                return Ok(AdbEndpoint { host, port });
            }
            return Err(PhontrolError::validation(
                "unsupported_adb_socket",
                format!(
                    "Unsupported ADB_SERVER_SOCKET {sock:?}. Only tcp:<host>:<port> is supported."
                ),
            ));
        }
    }

    let host = std::env::var("ANDROID_ADB_SERVER_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let port = match std::env::var("ANDROID_ADB_SERVER_PORT") {
        Ok(raw) if !raw.trim().is_empty() => {
            let p: u16 = raw.trim().parse().map_err(|_| {
                PhontrolError::validation(
                    "invalid_adb_port",
                    format!("Invalid ANDROID_ADB_SERVER_PORT: {raw:?}"),
                )
            })?;
            if p == 0 {
                return Err(PhontrolError::validation(
                    "invalid_adb_port",
                    format!("Invalid ANDROID_ADB_SERVER_PORT: {raw:?}"),
                ));
            }
            p
        }
        _ => 5037,
    };

    Ok(AdbEndpoint { host, port })
}

pub fn find_adb_binary() -> Result<String> {
    if let Ok(env_bin) = std::env::var("PHONTROL_ADB_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let bin_name = if cfg!(windows) { "adb.exe" } else { "adb" };
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Ok(candidate.to_string_lossy().to_string());
            }
        }
    }
    Err(PhontrolError::device(
        "adb_not_found",
        "Could not find `adb` on PATH. Install Android platform-tools (e.g. `brew install android-platform-tools`).",
    ))
}

pub fn quote_shell_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    let safe = arg
        .bytes()
        .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

pub fn quote_shell_args(args: &[&str]) -> String {
    args.iter()
        .map(|a| quote_shell_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn validate_package_name(pkg: &str) -> Result<()> {
    static PKG_RE: OnceLock<Regex> = OnceLock::new();
    let re = PKG_RE
        .get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$").unwrap());
    if !re.is_match(pkg) {
        return Err(PhontrolError::validation(
            "invalid_package",
            format!("Invalid Android package name: {pkg:?}"),
        ));
    }
    Ok(())
}

pub fn validate_uri(uri: &str) -> Result<()> {
    static URI_RE: OnceLock<Regex> = OnceLock::new();
    let re = URI_RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*://\S+$").unwrap());
    if uri.contains('\0') || uri.contains('\r') || uri.contains('\n') || !re.is_match(uri) {
        return Err(PhontrolError::validation(
            "invalid_uri",
            format!("Invalid URI (expected scheme://...): {uri:?}"),
        ));
    }
    Ok(())
}

pub fn validate_device_path(remote_path: &str) -> Result<()> {
    if !remote_path.starts_with('/')
        || remote_path.contains('\0')
        || remote_path.contains('\r')
        || remote_path.contains('\n')
    {
        return Err(PhontrolError::validation(
            "invalid_device_path",
            format!("Invalid Android device path (must start with '/'): {remote_path:?}"),
        ));
    }
    Ok(())
}

pub fn is_tailscale_ip(ip: &str) -> bool {
    let Ok(addr) = ip.trim().parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let o = addr.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

pub fn classify_host_security(host: &str) -> &'static str {
    let h = host.trim().to_ascii_lowercase();
    if matches!(h.as_str(), "127.0.0.1" | "::1" | "[::1]" | "localhost") {
        "loopback"
    } else if is_tailscale_ip(&h) {
        "cgnat_or_tailscale"
    } else {
        "remote_unencrypted"
    }
}

pub fn compute_device_key(hw_serial: &str, transport_serial: &str) -> (String, bool) {
    let cleaned = hw_serial.trim();
    let hw_available = !is_placeholder_serial(cleaned);
    let (prefix, material) = if hw_available {
        ("hw_", cleaned)
    } else {
        ("tr_", transport_serial)
    };
    let mut hasher = Sha256::new();
    hasher.update(material.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    (format!("{prefix}{}", &hex[..16]), hw_available)
}

pub fn validate_socket_name(name: &str) -> Result<()> {
    // Reject surrounding whitespace and enforce Android's 107-byte abstract Unix socket name cap.
    if name.is_empty()
        || name.len() > 107
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(PhontrolError::validation(
            "invalid_socket_name",
            format!(
                "Invalid abstract socket name: {name:?} (must be 1..=107 ASCII [A-Za-z0-9_.-])."
            ),
        ));
    }
    Ok(())
}

/// Core ADB transport abstraction so unit tests can run cleanly with a mock without touching a live device.
pub trait AdbClient {
    fn endpoint(&self) -> &AdbEndpoint;
    /// Optional path to the host `adb` CLI binary (None for mock/in-memory clients).
    fn adb_exe(&self) -> Option<&str> {
        None
    }
    fn run(
        &self,
        args: &[&str],
        serial: Option<&str>,
        timeout_sec: f64,
        check: bool,
    ) -> Result<CmdOutput>;
    fn run_bytes(&self, args: &[&str], serial: Option<&str>, timeout_sec: f64) -> Result<Vec<u8>>;
    fn connect_device_tcp(
        &self,
        serial: &str,
        device_port: u16,
        timeout_sec: f64,
    ) -> Result<TcpStream>;
    fn connect_device_localabstract(
        &self,
        _serial: &str,
        _socket_name: &str,
        _timeout_sec: f64,
    ) -> Result<TcpStream> {
        Err(PhontrolError::device(
            "localabstract_unsupported",
            "This ADB client does not support localabstract sockets.",
        ))
    }

    fn shell_raw(
        &self,
        serial: &str,
        cmd: &str,
        timeout_sec: f64,
        check: bool,
    ) -> Result<CmdOutput> {
        self.run(&["shell", cmd], Some(serial), timeout_sec, check)
    }

    fn shell_args(
        &self,
        serial: &str,
        args: &[&str],
        timeout_sec: f64,
        check: bool,
    ) -> Result<String> {
        let quoted = quote_shell_args(args);
        let out = self.shell_raw(serial, &quoted, timeout_sec, check)?;
        Ok(out.stdout)
    }

    fn getprop(&self, serial: &str, prop: &str, timeout_sec: f64) -> String {
        self.shell_args(serial, &["getprop", prop], timeout_sec, false)
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn list_devices(&self, timeout_sec: f64) -> Result<Vec<AdbDeviceInfo>> {
        let out = self.run(&["devices", "-l"], None, timeout_sec, true)?;
        let mut devices = Vec::new();
        for line in out.stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("List of devices")
                || trimmed.starts_with('*')
            {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let Some(serial) = parts.next() else { continue };
            let Some(state) = parts.next() else { continue };
            let mut model = String::new();
            let mut product = String::new();
            let mut device = String::new();
            let mut transport_id = String::new();
            for kv in parts {
                if let Some((k, v)) = kv.split_once(':') {
                    match k {
                        "model" => model = v.to_string(),
                        "product" => product = v.to_string(),
                        "device" => device = v.to_string(),
                        "transport_id" => transport_id = v.to_string(),
                        _ => {}
                    }
                }
            }
            devices.push(AdbDeviceInfo {
                serial: serial.to_string(),
                state: state.to_string(),
                model,
                product,
                device,
                transport_id,
            });
        }
        Ok(devices)
    }

    fn resolve_device(
        &self,
        serial_flag: Option<&str>,
        timeout_sec: f64,
    ) -> Result<ResolvedDevice> {
        let devices = self.list_devices(timeout_sec)?;
        let online: Vec<&AdbDeviceInfo> = devices.iter().filter(|d| d.state == "device").collect();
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

        let chosen = if let Some(req) = requested {
            if let Some(m) = online.iter().find(|d| d.serial == req) {
                m.serial.clone()
            } else {
                let detail = if devices.is_empty() {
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
                    format!("Requested device {req:?} is not online. Attached devices: {detail}."),
                ));
            }
        } else if online.is_empty() {
            if !devices.is_empty() {
                let states = devices
                    .iter()
                    .map(|d| format!("{}={}", d.serial, d.state))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(PhontrolError::device(
                    "device_unavailable",
                    format!(
                        "No online Android devices (attached: {states}). Authorize USB debugging."
                    ),
                ));
            }
            return Err(PhontrolError::device(
                "device_unavailable",
                "No Android devices connected via ADB.",
            ));
        } else if online.len() > 1 {
            let choices = online
                .iter()
                .map(|d| {
                    let label = if !d.model.is_empty() {
                        d.model.as_str()
                    } else if !d.product.is_empty() {
                        d.product.as_str()
                    } else {
                        "unknown"
                    };
                    format!("{} ({label})", d.serial)
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Err(PhontrolError::device(
                "device_ambiguous",
                format!(
                    "Multiple devices connected; pass -s/--serial or set PHONTROL_SERIAL: {choices}"
                ),
            ));
        } else {
            online[0].serial.clone()
        };

        let hw = read_validated_hardware_serial(self, &chosen, timeout_sec);
        let (device_key, hw_available) = compute_device_key(&hw, &chosen);
        Ok(ResolvedDevice {
            serial: chosen,
            device_key,
            hardware_serial: if hw_available { hw } else { String::new() },
            hardware_id_available: hw_available,
            endpoint: self.endpoint().clone(),
        })
    }

    fn screen_meta(&self, serial: &str, timeout_sec: f64) -> Result<ScreenMeta> {
        static SIZE_RE: OnceLock<Regex> = OnceLock::new();
        static FOCUS_RE: OnceLock<Regex> = OnceLock::new();
        static ROT_RE: OnceLock<Regex> = OnceLock::new();
        static SURF_ROT_RE: OnceLock<Regex> = OnceLock::new();

        let size_out = self.shell_args(serial, &["wm", "size"], timeout_sec, false)?;
        let size_re = SIZE_RE.get_or_init(|| Regex::new(r"(\d+)x(\d+)").unwrap());
        let (mut phys_w, mut phys_h) = (0i32, 0i32);
        for line in size_out.lines() {
            if let Some(cap) = size_re.captures(line) {
                phys_w = cap[1].parse().unwrap_or(0);
                phys_h = cap[2].parse().unwrap_or(0);
            }
        }

        let win_out = self.shell_args(serial, &["dumpsys", "window"], timeout_sec, false)?;
        let power_out = self.shell_args(serial, &["dumpsys", "power"], timeout_sec, false)?;

        let awake = power_out.contains("mWakefulness=Awake")
            || power_out.contains("Display Power: state=ON");
        let lock_known = win_out.contains("isKeyguardShowing=")
            || win_out.contains("mDreamingLockscreen=")
            || win_out.contains("mShowingLockscreen=")
            || win_out.contains("isStatusBarKeyguard=");
        let locked = win_out.contains("isKeyguardShowing=true")
            || win_out.contains("mDreamingLockscreen=true")
            || win_out.contains("mShowingLockscreen=true")
            || win_out.contains("isStatusBarKeyguard=true");

        let focus_re = FOCUS_RE.get_or_init(|| {
            Regex::new(r"mCurrentFocus=Window\{[^\s]+\s+\w+\s+([^\}\s]+)").unwrap()
        });
        let mut focus_window = String::new();
        let mut app_pkg = String::new();
        if let Some(cap) = focus_re.captures(&win_out) {
            focus_window = cap[1].to_string();
            if let Some((pkg, _)) = focus_window.split_once('/') {
                app_pkg = pkg.to_string();
            } else if focus_window.contains('.') {
                app_pkg = focus_window.clone();
            }
        }

        let rot_re = ROT_RE.get_or_init(|| Regex::new(r"mCurrentRotation=ROTATION_(\d+)").unwrap());
        let rotation = if let Some(cap) = rot_re.captures(&win_out) {
            let deg: i32 = cap[1].parse().unwrap_or(0);
            (deg / 90).rem_euclid(4)
        } else {
            let input_out = self.shell_args(serial, &["dumpsys", "input"], timeout_sec, false)?;
            let srot_re =
                SURF_ROT_RE.get_or_init(|| Regex::new(r"SurfaceOrientation:\s*(\d)").unwrap());
            srot_re
                .captures(&input_out)
                .and_then(|c| c[1].parse::<i32>().ok())
                .map(|r| r.rem_euclid(4))
                .unwrap_or(0)
        };

        let (width, height) = if rotation == 1 || rotation == 3 {
            (phys_h, phys_w)
        } else {
            (phys_w, phys_h)
        };

        Ok(ScreenMeta {
            width,
            height,
            physical_width: phys_w,
            physical_height: phys_h,
            rotation,
            app_pkg,
            focus_window,
            awake,
            locked,
            lock_known,
        })
    }

    fn wake(&self, serial: &str, timeout_sec: f64) -> Result<ScreenMeta> {
        self.shell_args(
            serial,
            &["input", "keyevent", "KEYCODE_WAKEUP"],
            timeout_sec,
            true,
        )?;
        thread::sleep(Duration::from_millis(400));
        let mut meta = self.screen_meta(serial, timeout_sec)?;
        if meta.locked {
            let w = if meta.width > 0 { meta.width } else { 720 };
            let h = if meta.height > 0 { meta.height } else { 1560 };
            let cx = (w / 2).to_string();
            let y1 = ((h as f64 * 0.85) as i32).to_string();
            let y2 = ((h as f64 * 0.20) as i32).to_string();
            self.shell_args(
                serial,
                &["input", "swipe", &cx, &y1, &cx, &y2, "250"],
                timeout_sec,
                true,
            )?;
            thread::sleep(Duration::from_millis(500));
            meta = self.screen_meta(serial, timeout_sec)?;
        }
        if meta.locked {
            return Err(PhontrolError::new(
                "device_locked",
                "Device is still locked (PIN/pattern/biometric lock). Remove screen lock on dedicated automation devices.",
            ));
        }
        Ok(meta)
    }

    fn set_stayon(&self, serial: &str, mode: &str, timeout_sec: f64) -> Result<Value> {
        let Some(new_raw) = stayon_to_raw(mode) else {
            return Err(PhontrolError::validation(
                "invalid_stayon",
                format!("Invalid stayon mode: {mode:?}"),
            ));
        };
        let prev_raw = self
            .shell_args(
                serial,
                &["settings", "get", "global", "stay_on_while_plugged_in"],
                timeout_sec,
                true,
            )?
            .trim()
            .to_string();
        self.shell_args(
            serial,
            &[
                "settings",
                "put",
                "global",
                "stay_on_while_plugged_in",
                new_raw,
            ],
            timeout_sec,
            true,
        )?;
        Ok(json!({
            "previous": stayon_from_raw(&prev_raw),
            "previous_raw": prev_raw,
            "current": mode,
            "current_raw": new_raw,
        }))
    }

    fn device_tailscale_ip(&self, serial: &str, timeout_sec: f64) -> Option<String> {
        static INET_RE: OnceLock<Regex> = OnceLock::new();
        let inet_re = INET_RE.get_or_init(|| Regex::new(r"inet\s+(\d+\.\d+\.\d+\.\d+)/").unwrap());
        // Strictly inspect `tailscale0` only — never scan arbitrary interfaces
        // (such as cellular CGNAT `rmnet0`) which also use 100.64.0.0/10.
        if let Ok(out) = self.shell_args(
            serial,
            &["ip", "-f", "inet", "addr", "show", "tailscale0"],
            timeout_sec,
            false,
        ) && let Some(cap) = inet_re.captures(&out)
            && is_tailscale_ip(&cap[1])
        {
            return Some(cap[1].to_string());
        }
        None
    }

    fn device_wifi_ip(&self, serial: &str, timeout_sec: f64) -> Result<String> {
        static INET_RE: OnceLock<Regex> = OnceLock::new();
        static SRC_RE: OnceLock<Regex> = OnceLock::new();
        let out = self.shell_args(
            serial,
            &["ip", "-f", "inet", "addr", "show", "wlan0"],
            timeout_sec,
            false,
        )?;
        let inet_re = INET_RE.get_or_init(|| Regex::new(r"inet\s+(\d+\.\d+\.\d+\.\d+)/").unwrap());
        if let Some(cap) = inet_re.captures(&out) {
            return Ok(cap[1].to_string());
        }
        let route = self.shell_args(serial, &["ip", "route"], timeout_sec, false)?;
        let src_re = SRC_RE.get_or_init(|| Regex::new(r"src\s+(\d+\.\d+\.\d+\.\d+)").unwrap());
        if let Some(cap) = src_re.captures(&route) {
            return Ok(cap[1].to_string());
        }
        Err(PhontrolError::new(
            "wifi_ip_not_found",
            "Could not determine device Wi-Fi IP address.",
        ))
    }

    fn wifi_enable(
        &self,
        resolved: &ResolvedDevice,
        port: u16,
        tailscale_only: bool,
    ) -> Result<Value> {
        if port < 1024 {
            return Err(PhontrolError::validation(
                "invalid_port",
                format!("Port must be between 1024 and 65535, got {port}."),
            ));
        }
        if resolved.serial.contains(':') {
            return Err(PhontrolError::validation(
                "already_wifi",
                format!(
                    "Device {} is already connected over TCP/IP.",
                    resolved.serial
                ),
            ));
        }
        let (ip, is_ts) = if tailscale_only {
            let ts_ip = self.device_tailscale_ip(&resolved.serial, 8.0).ok_or_else(|| {
                PhontrolError::new(
                    "tailscale_ip_not_found",
                    "No Tailscale IP (100.64.0.0/10) found on interface `tailscale0`. Connect Tailscale on the phone, or omit --tailscale for LAN Wi-Fi.",
                )
            })?;
            (ts_ip, true)
        } else {
            (self.device_wifi_ip(&resolved.serial, 8.0)?, false)
        };
        let target = format!("{ip}:{port}");
        let port_s = port.to_string();
        self.run(&["tcpip", &port_s], Some(&resolved.serial), 15.0, true)?;
        thread::sleep(Duration::from_millis(1500));

        let attempt = (|| -> Result<()> {
            let conn_out = self
                .run(&["connect", &target], None, 10.0, true)?
                .stdout
                .trim()
                .to_string();
            if !conn_out.to_lowercase().contains("connected") {
                return Err(PhontrolError::new(
                    "wifi_connect_failed",
                    format!("adb connect {target} failed: {conn_out}"),
                ));
            }
            if resolved.hardware_id_available {
                let remote_hw = self.getprop(&target, "ro.serialno", 5.0);
                if remote_hw != resolved.hardware_serial {
                    let _ = self.run(&["disconnect", &target], None, 5.0, false);
                    return Err(PhontrolError::new(
                        "wifi_identity_mismatch",
                        format!(
                            "Device at {target} reported ro.serialno={remote_hw:?}, expected {:?}.",
                            resolved.hardware_serial
                        ),
                    ));
                }
            }
            Ok(())
        })();

        if let Err(err) = attempt {
            let _ = self.run(&["usb"], Some(&resolved.serial), 10.0, false);
            return Err(err);
        }

        let transport_security = if is_ts {
            "tailscale_interface_selected"
        } else {
            "lan_unencrypted"
        };
        let warning = if is_ts {
            "Selected device `tailscale0` address (verify your host routes 100.64.0.0/10 over Tailscale). Note: Android adbd listens on 0.0.0.0:<port> across all interfaces until `phontrol wifi disable`."
        } else {
            "ADB over TCP/IP is unencrypted on your local network and adbd listens on 0.0.0.0:<port>. Prefer --tailscale on a private tailnet or trusted Wi-Fi."
        };
        Ok(json!({
            "usb_serial": resolved.serial,
            "wifi_serial": target,
            "ip": ip,
            "port": port,
            "tailscale": is_ts,
            "transport_security": transport_security,
            "adbd_listener_exposure": format!("0.0.0.0:{port}"),
            "warning": warning,
        }))
    }

    fn wifi_disable(&self, serial: &str, recorded_wifi_serial: &str) -> Result<Value> {
        self.run(&["usb"], Some(serial), 10.0, true)?;
        thread::sleep(Duration::from_millis(500));
        let to_disconnect = if serial.contains(':') {
            serial.to_string()
        } else {
            recorded_wifi_serial.to_string()
        };
        if !to_disconnect.is_empty() && to_disconnect.contains(':') {
            let _ = self.run(&["disconnect", &to_disconnect], None, 8.0, false);
        }
        Ok(json!({
            "restored_usb": true,
            "disconnected": if to_disconnect.is_empty() { Value::Null } else { Value::String(to_disconnect) },
        }))
    }

    fn open_uri(
        &self,
        serial: &str,
        uri: &str,
        mime: Option<&str>,
        pkg: Option<&str>,
        timeout_sec: f64,
    ) -> Result<String> {
        validate_uri(uri)?;
        let mut args: Vec<&str> =
            vec!["am", "start", "-a", "android.intent.action.VIEW", "-d", uri];
        if let Some(m) = mime {
            if m.contains('\0') || m.contains('\r') || m.contains('\n') {
                return Err(PhontrolError::validation(
                    "invalid_mime",
                    format!("Invalid MIME type: {m:?}"),
                ));
            }
            args.push("-t");
            args.push(m);
        }
        if uri.starts_with("content://") {
            args.push("--grant-read-uri-permission");
        }
        if let Some(p) = pkg {
            validate_package_name(p)?;
            args.push("-p");
            args.push(p);
        }
        let proc = self.shell_raw(serial, &quote_shell_args(&args), timeout_sec, false)?;
        let combined = [proc.stdout.trim(), proc.stderr.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let low = combined.to_lowercase();
        if proc.returncode != 0
            || low.contains("error:")
            || low.contains("exception")
            || low.contains("unable to resolve")
        {
            return Err(PhontrolError::new(
                "open_failed",
                format!(
                    "Failed to open URI: {}",
                    if combined.is_empty() {
                        format!("exit {}", proc.returncode)
                    } else {
                        combined
                    }
                ),
            ));
        }
        Ok(combined)
    }

    fn push_file(
        &self,
        serial: &str,
        local_path: &Path,
        remote_path: &str,
        timeout_sec: f64,
    ) -> Result<()> {
        validate_device_path(remote_path)?;
        if !local_path.is_file() {
            return Err(PhontrolError::validation(
                "file_not_found",
                format!("Local file not found: {}", local_path.display()),
            ));
        }
        if let Some(parent) = Path::new(remote_path).parent().and_then(|p| p.to_str()) {
            self.shell_args(serial, &["mkdir", "-p", parent], 10.0, true)?;
        }
        let local_str = local_path.to_string_lossy();
        self.run(
            &["push", &local_str, remote_path],
            Some(serial),
            timeout_sec,
            true,
        )?;
        Ok(())
    }

    fn pull_file(
        &self,
        serial: &str,
        remote_path: &str,
        local_path: &Path,
        timeout_sec: f64,
    ) -> Result<()> {
        validate_device_path(remote_path)?;
        if let Some(parent) = local_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PhontrolError::new(
                    "io_error",
                    format!("Failed to create dir {}: {e}", parent.display()),
                )
            })?;
        }
        let local_str = local_path.to_string_lossy();
        self.run(
            &["pull", remote_path, &local_str],
            Some(serial),
            timeout_sec,
            true,
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RealAdb {
    pub adb_bin: Option<String>,
    pub endpoint: AdbEndpoint,
}

const MAX_ADB_WIRE_BYTES: usize = 64 * 1024 * 1024;

enum WireDispatchError {
    /// Failed before the remote command started executing (safe to fall back to `adb` CLI).
    PreDispatch(PhontrolError),
    /// Failed after the remote command was accepted and started executing (MUST NOT replay).
    PostDispatch(PhontrolError),
}

fn is_io_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

fn read_exact_with_deadline<R: Read>(
    stream: &mut R,
    buf: &mut [u8],
    deadline: Instant,
    timeout_label: &str,
) -> std::result::Result<(), PhontrolError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        if Instant::now() >= deadline {
            return Err(PhontrolError::timeout(timeout_label, None));
        }
        match stream.read(&mut buf[offset..]) {
            Ok(0) => {
                return Err(PhontrolError::new(
                    "adb_protocol_error",
                    "Unexpected EOF while reading ADB wire stream.",
                ));
            }
            Ok(n) => offset += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_io_timeout(&e) => {
                return Err(PhontrolError::timeout(timeout_label, None));
            }
            Err(e) => {
                return Err(PhontrolError::new(
                    "adb_wire_error",
                    format!("ADB wire read failed: {e}"),
                ));
            }
        }
    }
    Ok(())
}

/// Decode an ADB `shell,v2` framed stream into stdout, stderr, and required 1-byte exit status.
/// Never fabricates exit code 0 on premature EOF or malformed exit packets.
pub fn decode_shell_v2_stream<R: Read>(
    reader: &mut R,
    deadline: Instant,
    timeout_sec: f64,
    mut set_timeout: impl FnMut(Duration),
) -> Result<CmdOutput> {
    let timeout_msg = format!("ADB shell timed out after {:.1}s.", timeout_sec);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit_code: Option<i32>;

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PhontrolError::timeout(&timeout_msg, None));
        }
        set_timeout(rem);

        let mut hdr = [0u8; 5];
        read_exact_with_deadline(reader, &mut hdr, deadline, &timeout_msg)?;

        let id = hdr[0];
        let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if len > MAX_ADB_WIRE_BYTES
            || stdout
                .len()
                .saturating_add(stderr.len())
                .saturating_add(len)
                > MAX_ADB_WIRE_BYTES
        {
            return Err(PhontrolError::new(
                "adb_wire_error",
                "ADB shell_v2 output exceeded 64 MiB cap.",
            ));
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(PhontrolError::timeout(&timeout_msg, None));
            }
            set_timeout(rem);
            read_exact_with_deadline(reader, &mut payload, deadline, &timeout_msg)?;
        }
        match id {
            1 => stdout.extend_from_slice(&payload),
            2 => stderr.extend_from_slice(&payload),
            3 => {
                if payload.len() != 1 {
                    return Err(PhontrolError::new(
                        "adb_protocol_error",
                        format!(
                            "ADB shell_v2 exit packet had invalid length {} (expected 1).",
                            payload.len()
                        ),
                    ));
                }
                exit_code = Some(payload[0] as i32);
                break;
            }
            _ => {}
        }
    }

    let code = exit_code.ok_or_else(|| {
        PhontrolError::new(
            "adb_protocol_error",
            "ADB shell_v2 stream ended without an exit status packet.",
        )
    })?;
    Ok(CmdOutput {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        returncode: code,
    })
}

impl RealAdb {
    pub fn new() -> Result<Self> {
        let endpoint = resolve_adb_endpoint()?;
        let adb_bin = find_adb_binary().ok();
        let client = Self { adb_bin, endpoint };
        if client.adb_bin.is_none() && client.open_adb_socket(1.5).is_err() {
            return Err(PhontrolError::device(
                "adb_not_found",
                "Could not find `adb` on PATH and no running ADB server answered on the configured TCP endpoint.",
            ));
        }
        Ok(client)
    }

    pub fn open_adb_socket(&self, timeout_sec: f64) -> Result<TcpStream> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(0.2, 120.0));
        self.open_adb_socket_until(deadline, timeout_sec)
    }

    fn open_adb_socket_until(&self, deadline: Instant, timeout_sec: f64) -> Result<TcpStream> {
        let addr_str = format!("{}:{}", self.endpoint.host, self.endpoint.port);
        let addrs: Vec<std::net::SocketAddr> = addr_str
            .to_socket_addrs()
            .map_err(|e| {
                PhontrolError::device(
                    "adb_connect_failed",
                    format!("Invalid ADB address {addr_str}: {e}"),
                )
            })?
            .collect();
        if addrs.is_empty() {
            return Err(PhontrolError::device(
                "adb_connect_failed",
                format!("Could not resolve {addr_str}"),
            ));
        }
        let mut last_err: Option<std::io::Error> = None;
        for addr in addrs {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(PhontrolError::timeout(
                    format!(
                        "ADB connect to {addr_str} timed out after {:.1}s.",
                        timeout_sec
                    ),
                    None,
                ));
            }
            match TcpStream::connect_timeout(&addr, rem) {
                Ok(stream) => {
                    let rem_after = deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(50));
                    let _ = stream.set_read_timeout(Some(rem_after));
                    let _ = stream.set_write_timeout(Some(rem_after));
                    return Ok(stream);
                }
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(e) = last_err {
            if is_io_timeout(&e) {
                return Err(PhontrolError::timeout(
                    format!(
                        "ADB connect to {addr_str} timed out after {:.1}s.",
                        timeout_sec
                    ),
                    None,
                ));
            }
            return Err(PhontrolError::device(
                "adb_connect_failed",
                format!("ADB socket connect failed ({addr_str}): {e}"),
            ));
        }
        Err(PhontrolError::device(
            "adb_connect_failed",
            format!("ADB socket connect failed ({addr_str})"),
        ))
    }

    pub fn tcp_host_query(&self, query: &str, timeout_sec: f64) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(0.2, 120.0));
        let timeout_msg = format!("ADB host query timed out after {:.1}s.", timeout_sec);
        let mut stream = self.open_adb_socket_until(deadline, timeout_sec)?;
        adb_wire_send(&mut stream, query, deadline, &timeout_msg)?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)?;
        let mut len_buf = [0u8; 4];
        read_exact_with_deadline(&mut stream, &mut len_buf, deadline, &timeout_msg)?;
        let len_str = std::str::from_utf8(&len_buf).map_err(|_| {
            PhontrolError::new("adb_protocol_error", "Non-UTF8 ADB wire length prefix.")
        })?;
        if !len_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(PhontrolError::new(
                "adb_protocol_error",
                format!("Invalid ADB wire length {len_str:?}"),
            ));
        }
        let n = usize::from_str_radix(len_str, 16).map_err(|_| {
            PhontrolError::new(
                "adb_protocol_error",
                format!("Invalid ADB wire length {len_str:?}"),
            )
        })?;
        if n > MAX_ADB_WIRE_BYTES {
            return Err(PhontrolError::new(
                "adb_wire_error",
                "ADB wire response exceeded 64 MiB cap.",
            ));
        }
        let mut body = vec![0u8; n];
        if n > 0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(PhontrolError::timeout(&timeout_msg, None));
            }
            let _ = stream.set_read_timeout(Some(rem));
            read_exact_with_deadline(&mut stream, &mut body, deadline, &timeout_msg)?;
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Execute a device shell command directly over the ADB TCP wire protocol (`shell,v2`) with zero subprocesses.
    fn tcp_shell_v2(
        &self,
        serial: &str,
        cmd: &str,
        timeout_sec: f64,
    ) -> std::result::Result<CmdOutput, WireDispatchError> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(0.1, 300.0));
        let timeout_msg = format!("ADB shell timed out after {:.1}s.", timeout_sec);
        let mut stream = self
            .open_adb_socket_until(deadline, timeout_sec)
            .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_send(
            &mut stream,
            &format!("host:transport:{serial}"),
            deadline,
            &timeout_msg,
        )
        .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)
            .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_send(
            &mut stream,
            &format!("shell,v2,TERM=dumb:{cmd}"),
            deadline,
            &timeout_msg,
        )
        .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)
            .map_err(WireDispatchError::PreDispatch)?;

        // Command has now started on the device — NEVER replay on any subsequent error!
        // Close remote stdin (shell,v2 ID_CLOSE_STDIN = 4, 0-byte payload) so commands
        // reading stdin receive EOF just like `Stdio::null()` on the CLI backend.
        let _ = stream.write_all(&[4, 0, 0, 0, 0]);

        let mut raw_stream = stream.try_clone().map_err(|e| {
            WireDispatchError::PostDispatch(PhontrolError::new(
                "adb_wire_error",
                format!("ADB socket clone failed: {e}"),
            ))
        })?;
        decode_shell_v2_stream(&mut raw_stream, deadline, timeout_sec, |rem| {
            let _ = stream.set_read_timeout(Some(rem));
        })
        .map_err(WireDispatchError::PostDispatch)
    }

    /// Execute a raw binary `exec:` stream (e.g. `screencap -p`) directly over ADB TCP with zero subprocesses.
    fn tcp_exec_bytes(
        &self,
        serial: &str,
        cmd: &str,
        timeout_sec: f64,
    ) -> std::result::Result<Vec<u8>, WireDispatchError> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(0.1, 300.0));
        let timeout_msg = format!("ADB exec timed out after {:.1}s.", timeout_sec);
        let mut stream = self
            .open_adb_socket_until(deadline, timeout_sec)
            .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_send(
            &mut stream,
            &format!("host:transport:{serial}"),
            deadline,
            &timeout_msg,
        )
        .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)
            .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_send(&mut stream, &format!("exec:{cmd}"), deadline, &timeout_msg)
            .map_err(WireDispatchError::PreDispatch)?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)
            .map_err(WireDispatchError::PreDispatch)?;

        // Command is now running — NEVER replay after OKAY.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 32 * 1024];
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(WireDispatchError::PostDispatch(PhontrolError::timeout(
                    &timeout_msg,
                    None,
                )));
            }
            let _ = stream.set_read_timeout(Some(rem));
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > MAX_ADB_WIRE_BYTES {
                        return Err(WireDispatchError::PostDispatch(PhontrolError::new(
                            "adb_wire_error",
                            "ADB exec output exceeded 64 MiB limit.",
                        )));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if is_io_timeout(&e) => {
                    return Err(WireDispatchError::PostDispatch(PhontrolError::timeout(
                        &timeout_msg,
                        None,
                    )));
                }
                Err(e) => {
                    return Err(WireDispatchError::PostDispatch(PhontrolError::new(
                        "adb_wire_error",
                        format!("ADB exec read failed: {e}"),
                    )));
                }
            }
        }
        Ok(buf)
    }

    fn build_cmd(&self, args: &[&str], serial: Option<&str>) -> Result<Command> {
        let bin = self.adb_bin.as_deref().ok_or_else(|| {
            PhontrolError::device(
                "adb_not_found",
                "This operation requires the `adb` binary on PATH.",
            )
        })?;
        let mut cmd = Command::new(bin);
        cmd.arg("-H").arg(&self.endpoint.host);
        cmd.arg("-P").arg(self.endpoint.port.to_string());
        if let Some(s) = serial {
            cmd.arg("-s").arg(s);
        }
        cmd.args(args);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        Ok(cmd)
    }

    fn run_raw_bytes(
        &self,
        args: &[&str],
        serial: Option<&str>,
        timeout_sec: f64,
    ) -> Result<(Vec<u8>, Vec<u8>, i32)> {
        let mut child = self.build_cmd(args, serial)?.spawn().map_err(|e| {
            PhontrolError::device(
                "adb_not_found",
                format!("Failed to execute adb ({:?}): {e}", self.adb_bin),
            )
        })?;

        let stdout_pipe = child.stdout.take().unwrap();
        let stderr_pipe = child.stderr.take().unwrap();

        let out_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            let mut limited = stdout_pipe.take((MAX_ADB_WIRE_BYTES + 1) as u64);
            let _ = limited.read_to_end(&mut buf);
            buf
        });
        let err_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            let mut limited = stderr_pipe.take((MAX_ADB_WIRE_BYTES + 1) as u64);
            let _ = limited.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.max(0.1));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        let subcmd = args.first().copied().unwrap_or("adb");
                        return Err(PhontrolError::timeout(
                            format!(
                                "ADB command `{subcmd}` timed out after {:.1}s.",
                                timeout_sec
                            ),
                            None,
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    return Err(PhontrolError::new(
                        "adb_error",
                        format!("Failed waiting for adb: {e}"),
                    ));
                }
            }
        };

        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        if stdout.len() > MAX_ADB_WIRE_BYTES || stderr.len() > MAX_ADB_WIRE_BYTES {
            return Err(PhontrolError::new(
                "adb_wire_error",
                "ADB subprocess output exceeded 64 MiB cap.",
            ));
        }
        Ok((stdout, stderr, status.code().unwrap_or(-1)))
    }
}

impl AdbClient for RealAdb {
    fn endpoint(&self) -> &AdbEndpoint {
        &self.endpoint
    }

    fn adb_exe(&self) -> Option<&str> {
        self.adb_bin.as_deref()
    }

    fn run(
        &self,
        args: &[&str],
        serial: Option<&str>,
        timeout_sec: f64,
        check: bool,
    ) -> Result<CmdOutput> {
        let started = Instant::now();
        // Fast zero-subprocess native TCP wire paths for `devices -l` and `shell <cmd>`.
        let wire_out: Option<CmdOutput> = if args == ["devices", "-l"] && serial.is_none() {
            match self.tcp_host_query("host:devices-l", timeout_sec) {
                Ok(body) => Some(CmdOutput {
                    stdout: format!("List of devices attached\n{body}"),
                    stderr: String::new(),
                    returncode: 0,
                }),
                Err(e) if e.exit_code == crate::errors::EXIT_TIMEOUT => return Err(e),
                Err(_) if self.adb_bin.is_some() => None,
                Err(e) => return Err(e),
            }
        } else if args.len() == 2
            && args[0] == "shell"
            && let Some(ser) = serial
        {
            match self.tcp_shell_v2(ser, args[1], timeout_sec) {
                Ok(out) => Some(out),
                // NEVER fall back/replay after the command was dispatched!
                Err(WireDispatchError::PostDispatch(e)) => return Err(e),
                Err(WireDispatchError::PreDispatch(e))
                    if e.exit_code == crate::errors::EXIT_TIMEOUT =>
                {
                    return Err(e);
                }
                Err(WireDispatchError::PreDispatch(_)) if self.adb_bin.is_some() => None,
                Err(WireDispatchError::PreDispatch(e)) => return Err(e),
            }
        } else {
            None
        };

        let out = if let Some(w) = wire_out {
            w
        } else {
            let rem = (timeout_sec - started.elapsed().as_secs_f64()).max(0.1);
            let (out_b, err_b, code) = self.run_raw_bytes(args, serial, rem)?;
            CmdOutput {
                stdout: String::from_utf8_lossy(&out_b).into_owned(),
                stderr: String::from_utf8_lossy(&err_b).into_owned(),
                returncode: code,
            }
        };

        if check && out.returncode != 0 {
            let msg = if !out.stderr.trim().is_empty() {
                out.stderr.trim().to_string()
            } else if !out.stdout.trim().is_empty() {
                out.stdout.trim().to_string()
            } else {
                let sub = args.first().copied().unwrap_or("adb");
                format!("adb `{sub}` exited with code {}", out.returncode)
            };
            let low = msg.to_lowercase();
            if low.contains("device offline")
                || low.contains("device unauthorized")
                || low.contains("not found")
                || low.contains("no devices")
            {
                return Err(PhontrolError::device("device_unavailable", msg));
            }
            return Err(PhontrolError::new("adb_failed", msg));
        }
        Ok(out)
    }

    fn run_bytes(&self, args: &[&str], serial: Option<&str>, timeout_sec: f64) -> Result<Vec<u8>> {
        let started = Instant::now();
        if args.len() >= 2
            && args[0] == "exec-out"
            && let Some(ser) = serial
        {
            let cmd = quote_shell_args(&args[1..]);
            match self.tcp_exec_bytes(ser, &cmd, timeout_sec) {
                Ok(bytes) => return Ok(bytes),
                Err(WireDispatchError::PostDispatch(e)) => return Err(e),
                Err(WireDispatchError::PreDispatch(e))
                    if e.exit_code == crate::errors::EXIT_TIMEOUT =>
                {
                    return Err(e);
                }
                Err(WireDispatchError::PreDispatch(_)) if self.adb_bin.is_some() => {}
                Err(WireDispatchError::PreDispatch(e)) => return Err(e),
            }
        }
        let rem = (timeout_sec - started.elapsed().as_secs_f64()).max(0.1);
        let (out_b, err_b, code) = self.run_raw_bytes(args, serial, rem)?;
        if code != 0 {
            let msg = String::from_utf8_lossy(&err_b).trim().to_string();
            return Err(PhontrolError::new(
                "adb_failed",
                if msg.is_empty() {
                    let sub = args.first().copied().unwrap_or("adb");
                    format!("adb `{sub}` exited with code {code}")
                } else {
                    msg
                },
            ));
        }
        Ok(out_b)
    }

    fn connect_device_tcp(
        &self,
        serial: &str,
        device_port: u16,
        timeout_sec: f64,
    ) -> Result<TcpStream> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(0.2, 120.0));
        let timeout_msg = format!(
            "ADB tcp:{device_port} connect timed out after {:.1}s.",
            timeout_sec
        );
        let mut stream = self.open_adb_socket_until(deadline, timeout_sec)?;
        adb_wire_send(
            &mut stream,
            &format!("host:transport:{serial}"),
            deadline,
            &timeout_msg,
        )?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)?;
        adb_wire_send(
            &mut stream,
            &format!("tcp:{device_port}"),
            deadline,
            &timeout_msg,
        )?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)?;
        Ok(stream)
    }

    fn connect_device_localabstract(
        &self,
        serial: &str,
        socket_name: &str,
        timeout_sec: f64,
    ) -> Result<TcpStream> {
        validate_socket_name(socket_name)?;
        if !timeout_sec.is_finite() || timeout_sec <= 0.0 {
            return Err(PhontrolError::validation(
                "invalid_timeout",
                "Timeout must be a positive finite number.",
            ));
        }
        let clamped = timeout_sec.clamp(0.2, 120.0);
        let deadline = Instant::now() + Duration::from_secs_f64(clamped);
        let timeout_msg = format!(
            "ADB localabstract:{socket_name} connect timed out after {:.1}s.",
            clamped
        );
        let mut stream = self.open_adb_socket_until(deadline, clamped)?;
        adb_wire_send(
            &mut stream,
            &format!("host:transport:{serial}"),
            deadline,
            &timeout_msg,
        )?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)?;
        adb_wire_send(
            &mut stream,
            &format!("localabstract:{socket_name}"),
            deadline,
            &timeout_msg,
        )?;
        adb_wire_expect_okay(&mut stream, deadline, &timeout_msg)?;
        Ok(stream)
    }
}

fn adb_wire_send(
    stream: &mut TcpStream,
    payload: &str,
    deadline: Instant,
    timeout_label: &str,
) -> Result<()> {
    if payload.len() > 0xffff {
        return Err(PhontrolError::new(
            "adb_protocol_error",
            format!(
                "ADB wire request length {} exceeds 65535-byte protocol limit.",
                payload.len()
            ),
        ));
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(PhontrolError::timeout(timeout_label, None));
    }
    let _ = stream.set_write_timeout(Some(rem));
    let msg = format!("{:04x}{}", payload.len(), payload);
    stream.write_all(msg.as_bytes()).map_err(|e| {
        if is_io_timeout(&e) {
            PhontrolError::timeout(timeout_label, None)
        } else {
            PhontrolError::new("adb_wire_error", format!("ADB wire write failed: {e}"))
        }
    })?;
    Ok(())
}

fn adb_wire_expect_okay(
    stream: &mut TcpStream,
    deadline: Instant,
    timeout_label: &str,
) -> Result<()> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(PhontrolError::timeout(timeout_label, None));
    }
    let _ = stream.set_read_timeout(Some(rem));
    let mut status = [0u8; 4];
    read_exact_with_deadline(stream, &mut status, deadline, timeout_label)?;
    if &status == b"OKAY" {
        return Ok(());
    }
    if &status != b"FAIL" {
        return Err(PhontrolError::new(
            "adb_protocol_error",
            format!(
                "Unexpected ADB wire status {:?} (expected OKAY or FAIL).",
                String::from_utf8_lossy(&status)
            ),
        ));
    }
    let mut len_buf = [0u8; 4];
    read_exact_with_deadline(stream, &mut len_buf, deadline, timeout_label)?;
    let len_str = std::str::from_utf8(&len_buf).map_err(|_| {
        PhontrolError::new("adb_protocol_error", "Malformed non-UTF8 ADB FAIL length.")
    })?;
    if !len_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PhontrolError::new(
            "adb_protocol_error",
            format!("Malformed ADB FAIL length {len_str:?}."),
        ));
    }
    let n = usize::from_str_radix(len_str, 16)
        .map_err(|_| PhontrolError::new("adb_protocol_error", "Malformed ADB FAIL length."))?
        .min(4096);
    let mut msg = vec![0u8; n];
    if n > 0 {
        read_exact_with_deadline(stream, &mut msg, deadline, timeout_label)?;
    }
    Err(PhontrolError::new(
        "adb_wire_failed",
        format!("ADB wire FAIL: {}", String::from_utf8_lossy(&msg)),
    ))
}
