use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[cfg(feature = "ios")]
pub mod coredevice;
#[cfg(feature = "ios")]
pub mod daemon;
pub mod discovery;
#[cfg(feature = "ios")]
pub mod driver;
#[cfg(feature = "ios")]
pub mod rax;
pub mod sim;
pub mod wda;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevicePlatform {
    Android,
    Ios,
    IosSim,
}

impl DevicePlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Ios => "ios",
            Self::IosSim => "ios-sim",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "android" => Some(Self::Android),
            "ios" | "iphone" | "ipad" => Some(Self::Ios),
            "ios-sim" | "sim" | "simulator" => Some(Self::IosSim),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IosDeviceInfo {
    pub udid: String,
    pub platform: DevicePlatform,
    pub state: String,
    pub transport: String,
    pub name: String,
    pub model: String,
    pub os_version: String,
    pub build_version: String,
    pub wifi_ip: Option<String>,
    pub battery_pct: Option<i64>,
    pub locked: Option<bool>,
    pub lock_known: bool,
    pub developer_mode: Option<bool>,
    pub device_key: String,
    pub backend_hint: String,
}

pub fn compute_ios_device_key(udid: &str, platform: DevicePlatform) -> String {
    let prefix = match platform {
        DevicePlatform::Ios => "ios_",
        DevicePlatform::IosSim => "sim_",
        DevicePlatform::Android => "tr_",
    };
    let mut hasher = Sha256::new();
    hasher.update(udid.trim().as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("{prefix}{}", &hex[..16])
}

pub fn parse_ios_major_version(ver: &str) -> Option<u32> {
    ver.trim().split('.').next()?.parse::<u32>().ok()
}

pub fn ios_backend_hint(os_version: &str, platform: DevicePlatform) -> String {
    if platform == DevicePlatform::IosSim {
        return "simctl+wda".to_string();
    }
    match parse_ios_major_version(os_version) {
        Some(v) if v >= 27 => "coredevice".to_string(),
        Some(v) if v >= 17 => "wda".to_string(),
        Some(_) => "legacy".to_string(),
        None => "auto".to_string(),
    }
}

/// Convert Apple `NSStringFromRect` (`{{x, y}, {w, h}}`) into `(x, y, w, h)`.
pub fn parse_cg_rect(raw: &str) -> Option<(f64, f64, f64, f64)> {
    let nums: Vec<f64> = raw
        .split(['{', '}', ',', ' ', '\t', '\r', '\n'])
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() == 4 && nums.iter().all(|v| v.is_finite()) {
        Some((nums[0], nums[1], nums[2], nums[3]))
    } else {
        None
    }
}

/// Convert screenshot pixel coordinates `(x, y)` into CoreDevice Universal HID
/// normalized coordinates (`0..=65535`).
pub fn pixel_to_hid_norm(x: i32, y: i32, width: i32, height: i32) -> (u16, u16) {
    let w = width.max(1) as f64;
    let h = height.max(1) as f64;
    let nx = ((x as f64 / w).clamp(0.0, 1.0) * 65535.0).round() as u16;
    let ny = ((y as f64 / h).clamp(0.0, 1.0) * 65535.0).round() as u16;
    (nx, ny)
}

/// Timestamp in Apple's 24 MHz mach tick units (48-bit), matching iOS 27's
/// CoreDevice HID timing expectations (nanoseconds are 41.7x too slow and trigger
/// unintended long-press/accent popups).
pub fn mach_24mhz_ticks_from_nanos(nanos: u128) -> u64 {
    let ticks = (nanos / 125).saturating_mul(3);
    (ticks as u64) & ((1u64 << 48) - 1)
}
