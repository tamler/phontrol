use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::adb::{AdbClient, RealAdb, validate_package_name};
use crate::browser::{DEFAULT_CHROME_SOCKET, browser_eval, browser_extract, browser_open};
use crate::comms::{contacts_list, sms_list_with_options};
#[cfg(feature = "ios")]
use crate::devices::{TargetDevice, resolve_target_device};
use crate::devices::{list_all_devices_report, resolve_device_with_aliases};
use crate::digest::{DigestOptions, parse_pkg_filters, run_digest, validate_digest_options};
use crate::doctor::run_doctor_with_state_dir;
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::intents::share_content_with_component;
use crate::notifications::wait_for_otp;
use crate::popups::dismiss_popups;
use crate::state::{DeviceStateStore, resolve_state_dir};
use crate::vision::parse_scales;
use crate::watch::inspect_pixel;
#[cfg(feature = "ios")]
use crate::watch::inspect_pixel_in_image;

const MAX_MCP_LINE_BYTES: usize = 1024 * 1024;

pub fn mcp_tools_schema() -> Value {
    json!([
        {
            "name": "phontrol_devices",
            "description": "List attached Android devices with optional --details (hardware_serial, device_key, Android version, IPs, battery, aliases).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "details": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "phontrol_doctor",
            "description": "Zero-mutation check of ADB, device authorization, screen lock, IME, u2 server, and OCR.",
            "inputSchema": {
                "type": "object",
                "properties": { "serial": { "type": "string" } }
            }
        },
        {
            "name": "phontrol_screen",
            "description": "Capture compact [epoch.n] UI tree with optional delta diff, interactive-only filter, and local OCR.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "diff": { "type": "boolean" },
                    "session": { "type": "string" },
                    "interactive": { "type": "boolean" },
                    "ocr": { "type": "boolean" },
                    "ocr_auto": { "type": "boolean" }
                }
            }
        },
        {
            "name": "phontrol_tap",
            "description": "Tap a verified ref (<epoch>.<n>) or coordinates (x,y).",
            "inputSchema": {
                "type": "object",
                "required": ["target"],
                "properties": {
                    "serial": { "type": "string" },
                    "target": { "type": "string" },
                    "long_ms": { "type": "integer", "minimum": 50, "maximum": 600000 },
                    "double": { "type": "boolean" }
                }
            }
        },
        {
            "name": "phontrol_hold",
            "description": "Press and hold a ref (<epoch>.<n>) or coordinates (x,y).",
            "inputSchema": {
                "type": "object",
                "required": ["target"],
                "properties": {
                    "serial": { "type": "string" },
                    "target": { "type": "string" },
                    "ms": { "type": "integer", "default": 1000, "minimum": 50, "maximum": 600000 }
                }
            }
        },
        {
            "name": "phontrol_tap_text",
            "description": "Find text in UI tree or OCR and tap it in a single turn.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "serial": { "type": "string" },
                    "query": { "type": "string" },
                    "exact": { "type": "boolean" },
                    "ocr": { "type": "boolean" },
                    "ocr_fallback": { "type": "boolean" },
                    "index": { "type": "integer", "minimum": 0 }
                }
            }
        },
        {
            "name": "phontrol_type",
            "description": "Type Unicode/emoji text via AdbKeyboard without touching clipboard.",
            "inputSchema": {
                "type": "object",
                "required": ["text"],
                "properties": {
                    "serial": { "type": "string" },
                    "text": { "type": "string" },
                    "ref": { "type": "string" },
                    "clear": { "type": "boolean" },
                    "enter": { "type": "boolean" }
                }
            }
        },
        {
            "name": "phontrol_scroll",
            "description": "Scroll screen in a direction (up, down, left, right).",
            "inputSchema": {
                "type": "object",
                "required": ["direction"],
                "properties": {
                    "serial": { "type": "string" },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "distance": { "type": "number", "minimum": 0.1, "maximum": 0.9 }
                }
            }
        },
        {
            "name": "phontrol_key",
            "description": "Press navigation/hardware key (home, back, enter, recents, power, volup, voldown).",
            "inputSchema": {
                "type": "object",
                "required": ["key"],
                "properties": {
                    "serial": { "type": "string" },
                    "key": { "type": "string" }
                }
            }
        },
        {
            "name": "phontrol_shade",
            "description": "Open or close the notification shade (Android statusbar / iOS top-edge swipe).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "serial": { "type": "string" },
                    "action": { "type": "string", "enum": ["open", "close"] }
                }
            }
        },
        {
            "name": "phontrol_open",
            "description": "Open a URL, deep link, or content URI via ACTION_VIEW.",
            "inputSchema": {
                "type": "object",
                "required": ["uri"],
                "properties": {
                    "serial": { "type": "string" },
                    "uri": { "type": "string" },
                    "mime": { "type": "string" },
                    "pkg": { "type": "string" }
                }
            }
        },
        {
            "name": "phontrol_share",
            "description": "Push local media and/or share text directly to an Android app via ACTION_SEND.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "file_path": { "type": "string" },
                    "to": { "type": "string" },
                    "component": { "type": "string" },
                    "text": { "type": "string" },
                    "mime": { "type": "string" }
                }
            }
        },
        {
            "name": "phontrol_wait",
            "description": "Wait until text/any_text/gone/package/not_pkg/frame stability/change predicates are satisfied.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "text": { "type": "string" },
                    "any_text": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "maxItems": 20
                    },
                    "gone": { "type": "string" },
                    "pkg": { "type": "string" },
                    "not_pkg": { "type": "string" },
                    "settle": { "type": "boolean" },
                    "stable_frame": { "type": "boolean" },
                    "change": { "type": "boolean" },
                    "ocr": { "type": "boolean" },
                    "samples": { "type": "integer", "default": 3, "minimum": 1, "maximum": 20 },
                    "timeout": { "type": "number", "default": 15.0, "minimum": 0.1, "maximum": 300.0 }
                }
            }
        },
        {
            "name": "phontrol_find_image",
            "description": "Find an icon or game sprite PNG on screen and optionally tap it.",
            "inputSchema": {
                "type": "object",
                "required": ["template_path"],
                "properties": {
                    "serial": { "type": "string" },
                    "template_path": { "type": "string" },
                    "threshold": { "type": "number", "default": 0.85, "minimum": 0.0, "maximum": 1.0 },
                    "crop": { "type": "string" },
                    "scales": { "type": "string", "default": "1.0" },
                    "tap": { "type": "boolean" }
                }
            }
        },
        {
            "name": "phontrol_pixel",
            "description": "Sample pixel RGB/hex at coordinates x,y and optionally verify an expected #RRGGBB color.",
            "inputSchema": {
                "type": "object",
                "required": ["coord"],
                "properties": {
                    "serial": { "type": "string" },
                    "coord": { "type": "string" },
                    "radius": { "type": "integer", "default": 0, "minimum": 0, "maximum": 50 },
                    "expect": { "type": "string" },
                    "tolerance": { "type": "number", "default": 20.0, "minimum": 0.0, "maximum": 442.0 }
                }
            }
        },
        {
            "name": "phontrol_popup_dismiss",
            "description": "Safely detect and dismiss Android permission dialogs or nag modals.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "policy": { "type": "string", "enum": ["allow", "deny", "dismiss"], "default": "dismiss" }
                }
            }
        },
        {
            "name": "phontrol_otp",
            "description": "Extract a 4-10 digit verification/2FA OTP code from notifications.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "from": { "type": "string" },
                    "pkg": { "type": "string" },
                    "timeout": { "type": "number", "default": 15.0, "minimum": 0.1, "maximum": 300.0 },
                    "min_digits": { "type": "integer", "default": 4, "minimum": 4, "maximum": 10 },
                    "max_digits": { "type": "integer", "default": 8, "minimum": 4, "maximum": 10 }
                }
            }
        },
        {
            "name": "phontrol_sms_list",
            "description": "Read SMS inbox/sent messages directly via Android content provider (zero screen capture); set include_mms=true to also merge MMS and mirrored Google Messages RCS text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "box": { "type": "string", "enum": ["inbox", "sent", "all"], "default": "inbox" },
                    "limit": { "type": "integer", "default": 20, "minimum": 1, "maximum": 200 },
                    "from": { "type": "string" },
                    "include_mms": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "phontrol_contacts",
            "description": "List or search phone contacts directly via Android content provider (zero screen capture).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 50, "minimum": 1, "maximum": 500 }
                }
            }
        },
        {
            "name": "phontrol_browser_open",
            "description": "Open an http/https URL in real mobile Chrome on the phone.",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "serial": { "type": "string" },
                    "url": { "type": "string" },
                    "pkg": { "type": "string" }
                }
            }
        },
        {
            "name": "phontrol_browser_text",
            "description": "Extract rendered page title, URL, and text from open mobile Chrome via CDP (zero screenshots/OCR).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "tab": { "type": "string" },
                    "max_chars": { "type": "integer", "default": 20000, "minimum": 100, "maximum": 500000 }
                }
            }
        },
        {
            "name": "phontrol_browser_eval",
            "description": "Evaluate JavaScript in an open mobile Chrome tab via Chrome DevTools Protocol.",
            "inputSchema": {
                "type": "object",
                "required": ["expression"],
                "properties": {
                    "serial": { "type": "string" },
                    "expression": { "type": "string" },
                    "tab": { "type": "string" }
                }
            }
        },
        {
            "name": "phontrol_digest",
            "description": "1-call stateful rollup of app notifications (grouped by app), new SMS, call state, and device health alerts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "since_last": { "type": "boolean", "default": false },
                    "cursor": { "type": "string", "default": "default", "minLength": 1, "maxLength": 64 },
                    "peek": { "type": "boolean", "default": false },
                    "reset": { "type": "boolean", "default": false },
                    "pkg": { "type": "string" },
                    "redact": { "type": "boolean", "default": false },
                    "max_items": { "type": "integer", "default": 50, "minimum": 1, "maximum": 100 },
                    "include_sms": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "phontrol_fill",
            "description": "Fill multiple labeled form inputs in 1 turn with upfront fail-closed preflight matching and optional submit tap.",
            "inputSchema": {
                "type": "object",
                "required": ["fields"],
                "properties": {
                    "serial": { "type": "string" },
                    "fields": {
                        "type": "object",
                        "minProperties": 1,
                        "maxProperties": 20,
                        "additionalProperties": { "type": "string" }
                    },
                    "submit": { "type": "string", "minLength": 1 },
                    "clear": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "phontrol_find_text",
            "description": "Search current screen for text without tapping; returns live [epoch.n] refs and coordinates.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "serial": { "type": "string" },
                    "query": { "type": "string", "minLength": 1 },
                    "exact": { "type": "boolean", "default": false },
                    "ocr": { "type": "boolean", "default": false },
                    "ocr_fallback": { "type": "boolean", "default": false },
                    "max_matches": { "type": "integer", "default": 50, "minimum": 1, "maximum": 200 }
                }
            }
        },
        {
            "name": "phontrol_scroll_to",
            "description": "Scroll step-by-step until matching text appears (stopping early at end-of-list) and optionally tap it.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "serial": { "type": "string" },
                    "query": { "type": "string", "minLength": 1 },
                    "direction": { "type": "string", "enum": ["down", "up", "left", "right"], "default": "down" },
                    "max_scrolls": { "type": "integer", "default": 6, "minimum": 0, "maximum": 30 },
                    "distance": { "type": "number", "default": 0.6, "minimum": 0.1, "maximum": 0.9 },
                    "exact": { "type": "boolean", "default": false },
                    "ocr": { "type": "boolean", "default": false },
                    "tap": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "phontrol_assert",
            "description": "1-call deterministic state assertion across text, gone, pkg, not_pkg, and unlocked predicates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "text": {
                        "oneOf": [
                            { "type": "string", "minLength": 1 },
                            { "type": "array", "items": { "type": "string", "minLength": 1 }, "maxItems": 20 }
                        ]
                    },
                    "gone": {
                        "oneOf": [
                            { "type": "string", "minLength": 1 },
                            { "type": "array", "items": { "type": "string", "minLength": 1 }, "maxItems": 20 }
                        ]
                    },
                    "pkg": { "type": "string" },
                    "not_pkg": { "type": "string" },
                    "unlocked": { "type": "boolean", "default": false },
                    "ocr": { "type": "boolean", "default": false }
                }
            }
        }
    ])
}

const KNOWN_TOOLS: &[&str] = &[
    "phontrol_devices",
    "phontrol_doctor",
    "phontrol_screen",
    "phontrol_tap",
    "phontrol_hold",
    "phontrol_tap_text",
    "phontrol_type",
    "phontrol_scroll",
    "phontrol_key",
    "phontrol_shade",
    "phontrol_open",
    "phontrol_share",
    "phontrol_wait",
    "phontrol_find_image",
    "phontrol_pixel",
    "phontrol_popup_dismiss",
    "phontrol_otp",
    "phontrol_sms_list",
    "phontrol_contacts",
    "phontrol_browser_open",
    "phontrol_browser_text",
    "phontrol_browser_eval",
    "phontrol_digest",
    "phontrol_fill",
    "phontrol_find_text",
    "phontrol_scroll_to",
    "phontrol_assert",
];

enum McpCallOutcome {
    Ok(Value),
    ToolError(Value),
    InvalidParams(String),
    ExecError(PhontrolError),
}

fn opt_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<&'a str>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("Parameter `{key}` must be a string.")),
    }
}

fn req_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<&'a str, String> {
    match opt_str(obj, key)? {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(format!(
            "Missing required non-empty string parameter `{key}`."
        )),
    }
}

fn opt_bool(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    default: bool,
) -> std::result::Result<bool, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("Parameter `{key}` must be a boolean.")),
    }
}

fn opt_u32_range(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    min: u32,
    max: u32,
) -> std::result::Result<Option<u32>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let Some(u) = n.as_u64() else {
                return Err(format!("Parameter `{key}` must be a non-negative integer."));
            };
            let Ok(v) = u32::try_from(u) else {
                return Err(format!("Parameter `{key}` out of range ({min}..={max})."));
            };
            if !(min..=max).contains(&v) {
                return Err(format!("Parameter `{key}` must be in {min}..={max}."));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("Parameter `{key}` must be an integer.")),
    }
}

fn opt_usize_range(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> std::result::Result<Option<usize>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let Some(u) = n.as_u64() else {
                return Err(format!("Parameter `{key}` must be a non-negative integer."));
            };
            let Ok(v) = usize::try_from(u) else {
                return Err(format!("Parameter `{key}` out of range ({min}..={max})."));
            };
            if !(min..=max).contains(&v) {
                return Err(format!("Parameter `{key}` must be in {min}..={max}."));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("Parameter `{key}` must be an integer.")),
    }
}

fn opt_f64_range(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    default: f64,
    min: f64,
    max: f64,
) -> std::result::Result<f64, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            let Some(f) = n.as_f64() else {
                return Err(format!("Parameter `{key}` must be a finite number."));
            };
            if !f.is_finite() || !(min..=max).contains(&f) {
                return Err(format!("Parameter `{key}` must be in {min}..={max}."));
            }
            Ok(f)
        }
        Some(_) => Err(format!("Parameter `{key}` must be a number.")),
    }
}

fn dispatch_mcp_tool(
    name: &str,
    args_val: &Value,
    default_serial: Option<&str>,
    state_dir: Option<&Path>,
    lock_timeout: f64,
) -> McpCallOutcome {
    if !KNOWN_TOOLS.contains(&name) {
        return McpCallOutcome::InvalidParams(format!("Unknown tool: {name}"));
    }
    let Some(obj) = args_val.as_object() else {
        return McpCallOutcome::InvalidParams("Tool `arguments` must be a JSON object.".into());
    };

    let serial_override = match opt_str(obj, "serial") {
        Ok(s) => s.map(str::trim).filter(|s| !s.is_empty()),
        Err(e) => return McpCallOutcome::InvalidParams(e),
    };
    let serial = serial_override.or(default_serial);

    // Pre-validate all tool arguments BEFORE touching ADB or acquiring any device lock!
    if name == "phontrol_doctor" {
        let sdir = resolve_state_dir(state_dir);
        return McpCallOutcome::Ok(run_doctor_with_state_dir(serial, &sdir));
    }
    if name == "phontrol_devices" {
        let details = match opt_bool(obj, "details", false) {
            Ok(b) => b,
            Err(e) => return McpCallOutcome::InvalidParams(e),
        };
        let sdir = resolve_state_dir(state_dir);
        return match list_all_devices_report(&sdir, details, 10.0, None) {
            Ok(data) => McpCallOutcome::Ok(data),
            Err(e) => McpCallOutcome::ExecError(e),
        };
    }

    // Validate per-tool arguments strictly.
    let validated = match name {
        "phontrol_screen" => (|| -> std::result::Result<_, String> {
            let diff = opt_bool(obj, "diff", false)?;
            let session = opt_str(obj, "session")?.unwrap_or("default").to_string();
            let interactive = opt_bool(obj, "interactive", false)?;
            let ocr = opt_bool(obj, "ocr", false)?;
            let ocr_auto = opt_bool(obj, "ocr_auto", false)?;
            Ok(
                json!({ "diff": diff, "session": session, "interactive": interactive, "ocr": ocr, "ocr_auto": ocr_auto }),
            )
        })(),
        "phontrol_tap" => (|| -> std::result::Result<_, String> {
            let target = req_str(obj, "target")?.to_string();
            let long_ms = opt_u32_range(obj, "long_ms", 50, 600_000)?;
            let dbl = opt_bool(obj, "double", false)?;
            Ok(json!({ "target": target, "long_ms": long_ms, "double": dbl }))
        })(),
        "phontrol_hold" => (|| -> std::result::Result<_, String> {
            let target = req_str(obj, "target")?.to_string();
            let ms = opt_u32_range(obj, "ms", 50, 600_000)?.unwrap_or(1000);
            Ok(json!({ "target": target, "ms": ms }))
        })(),
        "phontrol_tap_text" => (|| -> std::result::Result<_, String> {
            let query = req_str(obj, "query")?.to_string();
            let exact = opt_bool(obj, "exact", false)?;
            let ocr = opt_bool(obj, "ocr", false)?;
            let ocr_fb = opt_bool(obj, "ocr_fallback", false)?;
            let index = opt_usize_range(obj, "index", 0, 1000)?;
            Ok(
                json!({ "query": query, "exact": exact, "ocr": ocr, "ocr_fallback": ocr_fb, "index": index }),
            )
        })(),
        "phontrol_type" => (|| -> std::result::Result<_, String> {
            let text = match obj.get("text") {
                Some(Value::String(s)) => s.clone(),
                _ => return Err("Missing required string parameter `text`.".into()),
            };
            let ref_s = opt_str(obj, "ref")?.map(ToString::to_string);
            let clear = opt_bool(obj, "clear", false)?;
            let enter = opt_bool(obj, "enter", false)?;
            Ok(json!({ "text": text, "ref": ref_s, "clear": clear, "enter": enter }))
        })(),
        "phontrol_scroll" => (|| -> std::result::Result<_, String> {
            let dir = req_str(obj, "direction")?.to_string();
            if !matches!(dir.as_str(), "up" | "down" | "left" | "right") {
                return Err(format!(
                    "Invalid direction {dir:?}; expected up, down, left, or right."
                ));
            }
            let dist = opt_f64_range(obj, "distance", 0.6, 0.1, 0.9)?;
            Ok(json!({ "direction": dir, "distance": dist }))
        })(),
        "phontrol_key" => (|| -> std::result::Result<_, String> {
            let key = req_str(obj, "key")?.to_string();
            Ok(json!({ "key": key }))
        })(),
        "phontrol_shade" => (|| -> std::result::Result<_, String> {
            let action = req_str(obj, "action")?.to_ascii_lowercase();
            if action != "open" && action != "close" {
                return Err("phontrol_shade `action` must be 'open' or 'close'.".into());
            }
            Ok(json!({ "action": action }))
        })(),
        "phontrol_open" => (|| -> std::result::Result<_, String> {
            let uri = req_str(obj, "uri")?.to_string();
            let mime = opt_str(obj, "mime")?.map(ToString::to_string);
            let pkg = opt_str(obj, "pkg")?.map(ToString::to_string);
            Ok(json!({ "uri": uri, "mime": mime, "pkg": pkg }))
        })(),
        "phontrol_share" => (|| -> std::result::Result<_, String> {
            let fp = opt_str(obj, "file_path")?.map(ToString::to_string);
            let to = opt_str(obj, "to")?.map(ToString::to_string);
            let component = opt_str(obj, "component")?.map(ToString::to_string);
            let text = opt_str(obj, "text")?.map(ToString::to_string);
            let mime = opt_str(obj, "mime")?.map(ToString::to_string);
            if fp.is_none() && text.is_none() {
                return Err("phontrol_share requires `file_path` and/or `text`.".into());
            }
            Ok(
                json!({ "file_path": fp, "to": to, "component": component, "text": text, "mime": mime }),
            )
        })(),
        "phontrol_wait" => (|| -> std::result::Result<_, String> {
            let text = opt_str(obj, "text")?.map(ToString::to_string);
            let any_text = match obj.get("any_text") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    if arr.len() > 20 {
                        return Err("Parameter `any_text` supports at most 20 items.".into());
                    }
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return Err("Parameter `any_text` entries must be strings.".into());
                        };
                        if s.trim().is_empty() {
                            return Err("Parameter `any_text` entries cannot be blank.".into());
                        }
                        out.push(s.to_string());
                    }
                    out
                }
                Some(_) => return Err("Parameter `any_text` must be an array of strings.".into()),
            };
            let gone = opt_str(obj, "gone")?.map(ToString::to_string);
            let pkg = opt_str(obj, "pkg")?.map(ToString::to_string);
            let not_pkg = opt_str(obj, "not_pkg")?.map(ToString::to_string);
            if let Some(ref p) = pkg {
                validate_package_name(p).map_err(|e| e.message)?;
            }
            if let Some(ref np) = not_pkg {
                validate_package_name(np).map_err(|e| e.message)?;
            }
            if let (Some(p), Some(np)) = (&pkg, &not_pkg)
                && p == np
            {
                return Err("`pkg` and `not_pkg` cannot be identical.".into());
            }
            let settle = opt_bool(obj, "settle", false)?;
            let stable_frame = opt_bool(obj, "stable_frame", false)?;
            let change = opt_bool(obj, "change", false)?;
            if change && stable_frame {
                return Err("`change` and `stable_frame` cannot be combined.".into());
            }
            let ocr = opt_bool(obj, "ocr", false)?;
            let samples = opt_usize_range(obj, "samples", 1, 20)?.unwrap_or(3);
            let timeout = opt_f64_range(obj, "timeout", 15.0, 0.1, 300.0)?;
            if text.is_none()
                && any_text.is_empty()
                && gone.is_none()
                && pkg.is_none()
                && not_pkg.is_none()
                && !settle
                && !stable_frame
                && !change
            {
                return Err("phontrol_wait requires at least one predicate.".into());
            }
            Ok(json!({
                "text": text,
                "any_text": any_text,
                "gone": gone,
                "pkg": pkg,
                "not_pkg": not_pkg,
                "settle": settle,
                "stable_frame": stable_frame,
                "change": change,
                "ocr": ocr,
                "samples": samples,
                "timeout": timeout,
            }))
        })(),
        "phontrol_find_image" => (|| -> std::result::Result<_, String> {
            let tp = req_str(obj, "template_path")?.to_string();
            let threshold = opt_f64_range(obj, "threshold", 0.85, 0.0, 1.0)?;
            let crop = opt_str(obj, "crop")?.map(ToString::to_string);
            let scales = opt_str(obj, "scales")?.unwrap_or("1.0").to_string();
            let tap = opt_bool(obj, "tap", false)?;
            Ok(
                json!({ "template_path": tp, "threshold": threshold, "crop": crop, "scales": scales, "tap": tap }),
            )
        })(),
        "phontrol_pixel" => (|| -> std::result::Result<_, String> {
            let coord = req_str(obj, "coord")?.to_string();
            let radius = opt_u32_range(obj, "radius", 0, 50)?.unwrap_or(0);
            let expect = opt_str(obj, "expect")?.map(ToString::to_string);
            let tol = opt_f64_range(obj, "tolerance", 20.0, 0.0, 442.0)?;
            Ok(json!({ "coord": coord, "radius": radius, "expect": expect, "tolerance": tol }))
        })(),
        "phontrol_popup_dismiss" => (|| -> std::result::Result<_, String> {
            let policy = opt_str(obj, "policy")?.unwrap_or("dismiss").to_string();
            if !matches!(policy.as_str(), "allow" | "deny" | "dismiss") {
                return Err(format!(
                    "Invalid policy {policy:?}; expected allow, deny, or dismiss."
                ));
            }
            Ok(json!({ "policy": policy }))
        })(),
        "phontrol_otp" => (|| -> std::result::Result<_, String> {
            let from = opt_str(obj, "from")?.map(ToString::to_string);
            let pkg = opt_str(obj, "pkg")?.map(ToString::to_string);
            let timeout = opt_f64_range(obj, "timeout", 15.0, 0.1, 300.0)?;
            let min_d = opt_usize_range(obj, "min_digits", 4, 10)?.unwrap_or(4);
            let max_d = opt_usize_range(obj, "max_digits", 4, 10)?.unwrap_or(8);
            if min_d > max_d {
                return Err("min_digits cannot exceed max_digits.".into());
            }
            Ok(
                json!({ "from": from, "pkg": pkg, "timeout": timeout, "min_digits": min_d, "max_digits": max_d }),
            )
        })(),
        "phontrol_sms_list" => (|| -> std::result::Result<_, String> {
            let box_name = opt_str(obj, "box")?.unwrap_or("inbox").to_string();
            if !matches!(box_name.as_str(), "inbox" | "sent" | "all") {
                return Err(format!(
                    "Invalid box {box_name:?}; expected inbox, sent, or all."
                ));
            }
            let limit = opt_usize_range(obj, "limit", 1, 200)?.unwrap_or(20);
            let from = opt_str(obj, "from")?.map(ToString::to_string);
            let include_mms = opt_bool(obj, "include_mms", false)?;
            Ok(json!({ "box": box_name, "limit": limit, "from": from, "include_mms": include_mms }))
        })(),
        "phontrol_contacts" => (|| -> std::result::Result<_, String> {
            let query = opt_str(obj, "query")?.map(ToString::to_string);
            let limit = opt_usize_range(obj, "limit", 1, 500)?.unwrap_or(50);
            Ok(json!({ "query": query, "limit": limit }))
        })(),
        "phontrol_browser_open" => (|| -> std::result::Result<_, String> {
            let url = req_str(obj, "url")?.to_string();
            let pkg = opt_str(obj, "pkg")?.map(ToString::to_string);
            Ok(json!({ "url": url, "pkg": pkg }))
        })(),
        "phontrol_browser_text" => (|| -> std::result::Result<_, String> {
            let tab = opt_str(obj, "tab")?.map(ToString::to_string);
            let max_chars = opt_usize_range(obj, "max_chars", 100, 500_000)?.unwrap_or(20_000);
            Ok(json!({ "tab": tab, "max_chars": max_chars }))
        })(),
        "phontrol_browser_eval" => (|| -> std::result::Result<_, String> {
            let expr = req_str(obj, "expression")?.to_string();
            let tab = opt_str(obj, "tab")?.map(ToString::to_string);
            Ok(json!({ "expression": expr, "tab": tab }))
        })(),
        "phontrol_digest" => (|| -> std::result::Result<_, String> {
            let since_last = opt_bool(obj, "since_last", false)?;
            let cursor = opt_str(obj, "cursor")?.unwrap_or("default").to_string();
            let peek = opt_bool(obj, "peek", false)?;
            let reset = opt_bool(obj, "reset", false)?;
            let pkg = opt_str(obj, "pkg")?.map(ToString::to_string);
            let redact = opt_bool(obj, "redact", false)?;
            let max_items = opt_usize_range(obj, "max_items", 1, 100)?.unwrap_or(50);
            let include_sms = opt_bool(obj, "include_sms", true)?;
            let pkg_filters = parse_pkg_filters(pkg.as_deref()).map_err(|e| e.message)?;
            let opts = DigestOptions {
                since_last,
                cursor: cursor.clone(),
                peek,
                reset,
                pkg_filters,
                redact,
                max_items,
                include_sms,
            };
            validate_digest_options(&opts).map_err(|e| e.message)?;
            Ok(json!({
                "since_last": since_last,
                "cursor": cursor,
                "peek": peek,
                "reset": reset,
                "pkg": pkg,
                "redact": redact,
                "max_items": max_items,
                "include_sms": include_sms,
            }))
        })(),
        "phontrol_fill" => {
            (|| -> std::result::Result<_, String> {
                let Some(fmap) = obj.get("fields").and_then(Value::as_object) else {
                    return Err("Parameter `fields` must be a non-empty JSON object of {label: value} strings.".into());
                };
                if fmap.is_empty() || fmap.len() > 20 {
                    return Err("Parameter `fields` must contain between 1 and 20 entries.".into());
                }
                let mut pairs = Vec::with_capacity(fmap.len());
                for (k, val) in fmap {
                    if k.trim().is_empty() {
                        return Err("Field key in `fields` cannot be blank.".into());
                    }
                    let Some(s) = val.as_str() else {
                        return Err(format!("Field value for {k:?} must be a string."));
                    };
                    pairs.push(json!([k, s]));
                }
                let submit = opt_str(obj, "submit")?.map(ToString::to_string);
                if let Some(ref s) = submit
                    && s.trim().is_empty()
                {
                    return Err("Parameter `submit` cannot be blank.".into());
                }
                let clear = opt_bool(obj, "clear", false)?;
                Ok(json!({ "fields": pairs, "submit": submit, "clear": clear }))
            })()
        }
        "phontrol_find_text" => (|| -> std::result::Result<_, String> {
            let query = req_str(obj, "query")?.to_string();
            if query.trim().is_empty() {
                return Err("Parameter `query` cannot be blank.".into());
            }
            let exact = opt_bool(obj, "exact", false)?;
            let ocr = opt_bool(obj, "ocr", false)?;
            let ocr_fb = opt_bool(obj, "ocr_fallback", false)?;
            let max_matches = opt_usize_range(obj, "max_matches", 1, 200)?.unwrap_or(50);
            Ok(json!({
                "query": query,
                "exact": exact,
                "ocr": ocr,
                "ocr_fallback": ocr_fb,
                "max_matches": max_matches,
            }))
        })(),
        "phontrol_scroll_to" => (|| -> std::result::Result<_, String> {
            let query = req_str(obj, "query")?.to_string();
            if query.trim().is_empty() {
                return Err("Parameter `query` cannot be blank.".into());
            }
            let dir = opt_str(obj, "direction")?.unwrap_or("down").to_string();
            if !matches!(dir.as_str(), "down" | "up" | "left" | "right") {
                return Err(format!(
                    "Invalid direction {dir:?}; expected down, up, left, or right."
                ));
            }
            let max_scrolls = opt_usize_range(obj, "max_scrolls", 0, 30)?.unwrap_or(6);
            let distance = opt_f64_range(obj, "distance", 0.6, 0.1, 0.9)?;
            let exact = opt_bool(obj, "exact", false)?;
            let ocr = opt_bool(obj, "ocr", false)?;
            let tap = opt_bool(obj, "tap", false)?;
            Ok(json!({
                "query": query,
                "direction": dir,
                "max_scrolls": max_scrolls,
                "distance": distance,
                "exact": exact,
                "ocr": ocr,
                "tap": tap,
            }))
        })(),
        "phontrol_assert" => (|| -> std::result::Result<_, String> {
            let parse_str_arr = |key: &str| -> std::result::Result<Vec<String>, String> {
                match obj.get(key) {
                    None | Some(Value::Null) => Ok(Vec::new()),
                    Some(Value::String(s)) => {
                        if s.trim().is_empty() {
                            return Err(format!("Parameter `{key}` cannot be blank."));
                        }
                        Ok(vec![s.clone()])
                    }
                    Some(Value::Array(arr)) => {
                        if arr.len() > 20 {
                            return Err(format!("Parameter `{key}` supports at most 20 items."));
                        }
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Err(format!("Parameter `{key}` entries must be strings."));
                            };
                            if s.trim().is_empty() {
                                return Err(format!("Parameter `{key}` entries cannot be blank."));
                            }
                            out.push(s.to_string());
                        }
                        Ok(out)
                    }
                    Some(_) => Err(format!(
                        "Parameter `{key}` must be a string or an array of strings."
                    )),
                }
            };
            let text = parse_str_arr("text")?;
            let gone = parse_str_arr("gone")?;
            let pkg = opt_str(obj, "pkg")?.map(ToString::to_string);
            let not_pkg = opt_str(obj, "not_pkg")?.map(ToString::to_string);
            if let Some(ref p) = pkg {
                validate_package_name(p).map_err(|e| e.message)?;
            }
            if let Some(ref np) = not_pkg {
                validate_package_name(np).map_err(|e| e.message)?;
            }
            if let (Some(p), Some(np)) = (&pkg, &not_pkg)
                && p == np
            {
                return Err("`pkg` and `not_pkg` cannot be identical.".into());
            }
            let unlocked = opt_bool(obj, "unlocked", false)?;
            let ocr = opt_bool(obj, "ocr", false)?;
            if text.is_empty() && gone.is_empty() && pkg.is_none() && not_pkg.is_none() && !unlocked
            {
                return Err("phontrol_assert requires at least one predicate.".into());
            }
            Ok(json!({
                "text": text,
                "gone": gone,
                "pkg": pkg,
                "not_pkg": not_pkg,
                "unlocked": unlocked,
                "ocr": ocr,
            }))
        })(),
        _ => unreachable!(),
    };

    let v = match validated {
        Ok(val) => val,
        Err(msg) => return McpCallOutcome::InvalidParams(msg),
    };

    let sdir = resolve_state_dir(state_dir);

    #[cfg(feature = "ios")]
    if let Ok(TargetDevice::Ios(ios_drv)) = resolve_target_device(serial, None, &sdir, 10.0) {
        let needs_lock = !matches!(
            name,
            "phontrol_pixel" | "phontrol_wait" | "phontrol_assert" | "phontrol_find_text"
        );
        let _lock = if needs_lock {
            match ios_drv.store.lock(lock_timeout) {
                Ok(g) => Some(g),
                Err(e) => return McpCallOutcome::ExecError(e),
            }
        } else {
            None
        };
        let ios_res: Result<Value> = match name {
            "phontrol_screen" => {
                let mode = if v["ocr"].as_bool() == Some(true) {
                    "on"
                } else if v["ocr_auto"].as_bool() == Some(true) {
                    "auto"
                } else {
                    "off"
                };
                ios_drv.capture_screen(
                    v["diff"].as_bool().unwrap_or(false),
                    v["session"].as_str().unwrap_or("default"),
                    mode,
                    Some(120),
                    v["interactive"].as_bool().unwrap_or(false),
                )
            }
            "phontrol_tap" => ios_drv.tap(
                v["target"].as_str().unwrap(),
                v["long_ms"].as_u64().map(|x| x as u32),
                v["double"].as_bool().unwrap_or(false),
            ),
            "phontrol_hold" => ios_drv.tap(
                v["target"].as_str().unwrap(),
                Some(v["ms"].as_u64().unwrap_or(1000) as u32),
                false,
            ),
            "phontrol_tap_text" => {
                let mode = if v["ocr"].as_bool() == Some(true) {
                    "on"
                } else if v["ocr_fallback"].as_bool() == Some(true) {
                    "auto"
                } else {
                    "off"
                };
                ios_drv.tap_text(
                    v["query"].as_str().unwrap(),
                    v["exact"].as_bool().unwrap_or(false),
                    mode,
                    v["index"].as_u64().map(|x| x as usize),
                    None,
                    false,
                )
            }
            "phontrol_find_text" => {
                let mode = if v["ocr"].as_bool() == Some(true) {
                    "on"
                } else if v["ocr_fallback"].as_bool() == Some(true) {
                    "auto"
                } else {
                    "off"
                };
                ios_drv.find_text(
                    v["query"].as_str().unwrap(),
                    v["exact"].as_bool().unwrap_or(false),
                    mode,
                    v["max_matches"].as_u64().unwrap_or(50) as usize,
                )
            }
            "phontrol_scroll_to" => ios_drv.scroll_to(
                v["query"].as_str().unwrap(),
                v["direction"].as_str().unwrap_or("down"),
                v["max_scrolls"].as_u64().unwrap_or(6) as usize,
                v["distance"].as_f64().unwrap_or(0.6),
                v["exact"].as_bool().unwrap_or(false),
                v["ocr"].as_bool().unwrap_or(false),
                v["tap"].as_bool().unwrap_or(false),
            ),
            "phontrol_assert" => {
                let texts: Vec<String> = v["text"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let gones: Vec<String> = v["gone"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                ios_drv.assert_state(
                    &texts,
                    &gones,
                    v["pkg"].as_str(),
                    v["not_pkg"].as_str(),
                    v["unlocked"].as_bool().unwrap_or(false),
                    v["ocr"].as_bool().unwrap_or(false),
                )
            }
            "phontrol_type" => ios_drv.type_text(
                v["text"].as_str().unwrap(),
                v["ref"].as_str(),
                v["clear"].as_bool().unwrap_or(false),
                v["enter"].as_bool().unwrap_or(false),
            ),
            "phontrol_scroll" => ios_drv.scroll(
                v["direction"].as_str().unwrap_or("down"),
                v["distance"].as_f64().unwrap_or(0.6),
            ),
            "phontrol_key" => ios_drv.key(v["key"].as_str().unwrap()),
            "phontrol_shade" => ios_drv.shade(v["action"].as_str() == Some("open")),
            "phontrol_open" => ios_drv.open_uri(v["uri"].as_str().unwrap(), v["pkg"].as_str()),
            "phontrol_wait" => {
                let any_texts: Vec<String> = v["any_text"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                ios_drv.wait_for(
                    v["text"].as_str(),
                    &any_texts,
                    v["gone"].as_str(),
                    v["pkg"].as_str(),
                    v["not_pkg"].as_str(),
                    v["change"].as_bool().unwrap_or(false),
                    v["stable_frame"].as_bool().unwrap_or(false),
                    v["ocr"].as_bool().unwrap_or(false),
                    v["timeout"].as_f64().unwrap_or(30.0),
                    0.3,
                )
            }
            "phontrol_find_image" => {
                let scales = parse_scales(v["scales"].as_str().unwrap_or("1.0"))
                    .unwrap_or_else(|_| vec![1.0]);
                ios_drv.find_image(
                    Path::new(v["template"].as_str().unwrap()),
                    v["threshold"].as_f64().unwrap_or(0.85),
                    v["crop"].as_str(),
                    &scales,
                    v["tap"].as_bool().unwrap_or(false),
                )
            }
            "phontrol_pixel" => ios_drv.capture_image().and_then(|img| {
                inspect_pixel_in_image(
                    &img,
                    v["coord"].as_str().unwrap(),
                    v["radius"].as_u64().unwrap_or(0) as u32,
                    v["expect"].as_str(),
                    v["tolerance"].as_f64().unwrap_or(20.0),
                )
            }),
            other => Err(PhontrolError::device(
                "unsupported_on_ios",
                format!("MCP tool `{other}` is Android-only."),
            )),
        };
        return match ios_res {
            Ok(data) => McpCallOutcome::Ok(data),
            Err(e) => McpCallOutcome::ExecError(e),
        };
    }

    let adb = match RealAdb::new() {
        Ok(a) => a,
        Err(e) => return McpCallOutcome::ExecError(e),
    };
    let dev = match resolve_device_with_aliases(&adb, serial, &sdir, 10.0) {
        Ok(d) => d,
        Err(e) => return McpCallOutcome::ExecError(e),
    };
    let store = match DeviceStateStore::new(sdir, &dev.device_key) {
        Ok(s) => s,
        Err(e) => return McpCallOutcome::ExecError(e),
    };
    let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());

    // Only lock for mutating or arbitrary-JS operations (keep fixed read-only queries lock-free).
    let needs_lock = !matches!(
        name,
        "phontrol_pixel"
            | "phontrol_otp"
            | "phontrol_wait"
            | "phontrol_assert"
            | "phontrol_sms_list"
            | "phontrol_contacts"
            | "phontrol_browser_text"
            | "phontrol_digest"
    );
    let _lock = if needs_lock {
        match store.lock(lock_timeout) {
            Ok(g) => Some(g),
            Err(e) => return McpCallOutcome::ExecError(e),
        }
    } else {
        None
    };

    let exec_res: Result<Value> = match name {
        "phontrol_screen" => {
            let mode = if v["ocr"].as_bool() == Some(true) {
                "on"
            } else if v["ocr_auto"].as_bool() == Some(true) {
                "auto"
            } else {
                "off"
            };
            drv.capture_screen_with_options(
                v["diff"].as_bool().unwrap_or(false),
                v["session"].as_str().unwrap_or("default"),
                mode,
                Some(120),
                Some(80),
                false,
                None,
                v["interactive"].as_bool().unwrap_or(false),
            )
        }
        "phontrol_tap" => drv.tap(
            v["target"].as_str().unwrap(),
            v["long_ms"].as_u64().map(|x| x as u32),
            v["double"].as_bool().unwrap_or(false),
            true,
            false,
        ),
        "phontrol_hold" => drv.hold(
            v["target"].as_str().unwrap(),
            v["ms"].as_u64().unwrap() as u32,
            true,
            false,
        ),
        "phontrol_tap_text" => {
            let mode = if v["ocr"].as_bool() == Some(true) {
                "on"
            } else if v["ocr_fallback"].as_bool() == Some(true) {
                "fallback"
            } else {
                "off"
            };
            drv.tap_text(
                v["query"].as_str().unwrap(),
                v["exact"].as_bool().unwrap_or(false),
                mode,
                v["index"].as_u64().map(|x| x as usize),
                None,
                false,
            )
        }
        "phontrol_type" => drv.type_text(
            v["text"].as_str().unwrap(),
            v["ref"].as_str(),
            v["clear"].as_bool().unwrap_or(false),
            v["enter"].as_bool().unwrap_or(false),
            true,
            false,
        ),
        "phontrol_scroll" => drv.scroll(
            v["direction"].as_str().unwrap(),
            v["distance"].as_f64().unwrap(),
            350,
        ),
        "phontrol_key" => drv.press_key(v["key"].as_str().unwrap()),
        "phontrol_shade" => drv.shade(v["action"].as_str() == Some("open")),
        "phontrol_open" => {
            let uri = v["uri"].as_str().unwrap();
            adb.open_uri(
                &dev.serial,
                uri,
                v["mime"].as_str(),
                v["pkg"].as_str(),
                15.0,
            )
            .map(|output| json!({ "uri": uri, "output": output }))
        }
        "phontrol_share" => {
            let fp = v["file_path"].as_str().map(PathBuf::from);
            share_content_with_component(
                &adb,
                &dev.serial,
                fp.as_deref(),
                v["text"].as_str(),
                v["to"].as_str(),
                v["component"].as_str(),
                v["mime"].as_str(),
                None,
                true,
                6.0,
                30.0,
            )
        }
        "phontrol_wait" => {
            let any_text: Vec<String> = v["any_text"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            drv.wait_for_extended(
                v["text"].as_str(),
                &any_text,
                v["gone"].as_str(),
                v["pkg"].as_str(),
                v["not_pkg"].as_str(),
                v["settle"].as_bool().unwrap_or(false),
                v["stable_frame"].as_bool().unwrap_or(false),
                v["change"].as_bool().unwrap_or(false),
                None,
                v["ocr"].as_bool().unwrap_or(false),
                false,
                v["samples"].as_u64().unwrap_or(3) as usize,
                1.5,
                0.3,
                v["timeout"].as_f64().unwrap(),
            )
        }
        "phontrol_find_image" => {
            parse_scales(v["scales"].as_str().unwrap_or("1.0")).and_then(|sc| {
                drv.find_image(
                    Path::new(v["template_path"].as_str().unwrap()),
                    v["threshold"].as_f64().unwrap(),
                    v["crop"].as_str(),
                    &sc,
                    v["tap"].as_bool().unwrap_or(false),
                    None,
                )
            })
        }
        "phontrol_pixel" => inspect_pixel(
            &drv,
            v["coord"].as_str().unwrap(),
            v["radius"].as_u64().unwrap() as u32,
            v["expect"].as_str(),
            v["tolerance"].as_f64().unwrap(),
        ),
        "phontrol_popup_dismiss" => {
            dismiss_popups(&drv, v["policy"].as_str().unwrap(), 3, false, 0.35)
        }
        "phontrol_otp" => wait_for_otp(
            &adb,
            &dev.serial,
            v["from"].as_str(),
            v["pkg"].as_str(),
            v["timeout"].as_f64().unwrap(),
            1.0,
            false,
            v["min_digits"].as_u64().unwrap() as usize,
            v["max_digits"].as_u64().unwrap() as usize,
        ),
        "phontrol_sms_list" => sms_list_with_options(
            &adb,
            &dev.serial,
            v["box"].as_str().unwrap(),
            v["limit"].as_u64().unwrap() as usize,
            v["from"].as_str(),
            v["include_mms"].as_bool().unwrap_or(false),
        ),
        "phontrol_contacts" => contacts_list(
            &adb,
            &dev.serial,
            v["query"].as_str(),
            v["limit"].as_u64().unwrap() as usize,
        ),
        "phontrol_browser_open" => browser_open(
            &adb,
            &dev.serial,
            v["url"].as_str().unwrap(),
            v["pkg"].as_str(),
        ),
        "phontrol_browser_text" => browser_extract(
            &adb,
            &dev.serial,
            "text",
            v["tab"].as_str(),
            DEFAULT_CHROME_SOCKET,
            v["max_chars"].as_u64().unwrap() as usize,
            15.0,
        ),
        "phontrol_browser_eval" => browser_eval(
            &adb,
            &dev.serial,
            v["expression"].as_str().unwrap(),
            v["tab"].as_str(),
            DEFAULT_CHROME_SOCKET,
            15.0,
        ),
        "phontrol_digest" => parse_pkg_filters(v["pkg"].as_str()).and_then(|pkg_filters| {
            let opts = DigestOptions {
                since_last: v["since_last"].as_bool().unwrap_or(false),
                cursor: v["cursor"].as_str().unwrap_or("default").to_string(),
                peek: v["peek"].as_bool().unwrap_or(false),
                reset: v["reset"].as_bool().unwrap_or(false),
                pkg_filters,
                redact: v["redact"].as_bool().unwrap_or(false),
                max_items: v["max_items"].as_u64().unwrap_or(50) as usize,
                include_sms: v["include_sms"].as_bool().unwrap_or(true),
            };
            run_digest(&adb, &dev.serial, &store, &opts, lock_timeout)
        }),
        "phontrol_fill" => {
            if store.load_macro().is_some() {
                Err(PhontrolError::validation(
                    "macro_fill_unsupported",
                    "Cannot run `phontrol_fill` while macro recording is active.",
                ))
            } else {
                let pairs: Vec<(String, String)> = v["fields"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|pair| {
                                let a = pair.as_array()?;
                                Some((
                                    a.first()?.as_str()?.to_string(),
                                    a.get(1)?.as_str()?.to_string(),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                drv.fill_form(
                    &pairs,
                    v["submit"].as_str(),
                    v["clear"].as_bool().unwrap_or(false),
                    false,
                )
            }
        }
        "phontrol_find_text" => {
            let mode = if v["ocr"].as_bool() == Some(true) {
                "on"
            } else if v["ocr_fallback"].as_bool() == Some(true) {
                "fallback"
            } else {
                "off"
            };
            drv.find_text_limited(
                v["query"].as_str().unwrap(),
                v["exact"].as_bool().unwrap_or(false),
                mode,
                v["max_matches"].as_u64().unwrap_or(50) as usize,
            )
        }
        "phontrol_scroll_to" => drv.scroll_to(
            v["query"].as_str().unwrap(),
            v["direction"].as_str().unwrap(),
            v["max_scrolls"].as_u64().unwrap() as usize,
            v["distance"].as_f64().unwrap(),
            v["exact"].as_bool().unwrap_or(false),
            v["ocr"].as_bool().unwrap_or(false),
            v["tap"].as_bool().unwrap_or(false),
        ),
        "phontrol_assert" => {
            let to_vec = |k: &str| -> Vec<String> {
                v[k].as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            drv.assert_state(
                &to_vec("text"),
                &to_vec("gone"),
                v["pkg"].as_str(),
                v["not_pkg"].as_str(),
                v["unlocked"].as_bool().unwrap_or(false),
                v["ocr"].as_bool().unwrap_or(false),
            )
        }
        _ => unreachable!(),
    };

    match exec_res {
        Ok(mut data) => {
            if name == "phontrol_pixel"
                && data.get("matched").and_then(Value::as_bool) == Some(false)
            {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("code".into(), json!("color_mismatch"));
                }
                return McpCallOutcome::ToolError(data);
            }
            if name == "phontrol_assert"
                && data.get("passed").and_then(Value::as_bool) == Some(false)
            {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("code".into(), json!("assertion_failed"));
                }
                return McpCallOutcome::ToolError(data);
            }
            McpCallOutcome::Ok(data)
        }
        Err(e) => McpCallOutcome::ExecError(e),
    }
}

#[derive(Debug, Default)]
pub struct McpSession {
    pub initialized: bool,
}

fn is_valid_jsonrpc_id(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Number(_) | Value::Null)
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

impl McpSession {
    pub fn handle_request(
        &mut self,
        req: &Value,
        default_serial: Option<&str>,
        state_dir: Option<&Path>,
        lock_timeout: f64,
    ) -> Option<Value> {
        let Some(obj) = req.as_object() else {
            return Some(rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: JSON-RPC message must be an object.",
            ));
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            let id = obj
                .get("id")
                .filter(|v| is_valid_jsonrpc_id(v))
                .cloned()
                .unwrap_or(Value::Null);
            return Some(rpc_error(
                id,
                -32600,
                "Invalid Request: `jsonrpc` must be \"2.0\".",
            ));
        }
        let has_id = obj.contains_key("id");
        let id = if has_id {
            let raw_id = obj.get("id").unwrap();
            if !is_valid_jsonrpc_id(raw_id) {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: `id` must be a string, number, or null.",
                ));
            }
            raw_id.clone()
        } else {
            Value::Null
        };

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(rpc_error(
                id,
                -32600,
                "Invalid Request: `method` must be a string.",
            ));
        };

        // Valid notifications (no `id` key) receive no response.
        if !has_id {
            return None;
        }

        let response = match method {
            "initialize" => {
                if let Some(params) = obj.get("params")
                    && !params.is_object()
                {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: `initialize` params must be an object.",
                    ));
                }
                self.initialized = true;
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "phontrol",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => {
                if !self.initialized {
                    return Some(rpc_error(
                        id,
                        -32002,
                        "Server not initialized; call `initialize` first.",
                    ));
                }
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": mcp_tools_schema() }
                })
            }
            "tools/call" => {
                if !self.initialized {
                    return Some(rpc_error(
                        id,
                        -32002,
                        "Server not initialized; call `initialize` first.",
                    ));
                }
                let Some(params) = obj.get("params").and_then(Value::as_object) else {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: `tools/call` params must be an object.",
                    ));
                };
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: `tools/call` requires string `name`.",
                    ));
                };
                let tool_args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match dispatch_mcp_tool(
                    tool_name,
                    &tool_args,
                    default_serial,
                    state_dir,
                    lock_timeout,
                ) {
                    McpCallOutcome::InvalidParams(msg) => rpc_error(id, -32602, msg),
                    McpCallOutcome::Ok(data) => {
                        let text =
                            serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "isError": false,
                            }
                        })
                    }
                    McpCallOutcome::ToolError(data) => {
                        let text =
                            serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "isError": true,
                            }
                        })
                    }
                    McpCallOutcome::ExecError(err) => {
                        let mut payload = json!({
                            "ok": false,
                            "code": err.code,
                            "message": err.message,
                        });
                        if let Some(ref d) = err.data {
                            payload["data"] = d.clone();
                        }
                        let text =
                            serde_json::to_string(&payload).unwrap_or_else(|_| err.message.clone());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "isError": true,
                            }
                        })
                    }
                }
            }
            _ => rpc_error(id, -32601, format!("Method not found: {method}")),
        };
        Some(response)
    }
}

/// Convenience wrapper for stateless or initialized single-request testing.
pub fn handle_mcp_request(
    session: &mut McpSession,
    req: &Value,
    default_serial: Option<&str>,
    state_dir: Option<&Path>,
    lock_timeout: f64,
) -> Option<Value> {
    session.handle_request(req, default_serial, state_dir, lock_timeout)
}

fn read_bounded_stdio_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<std::result::Result<String, &'static str>>> {
    let mut buf = Vec::new();
    let mut overflow = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if buf.is_empty() && !overflow {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let chunk = &avail[..pos];
            if !overflow && buf.len() + chunk.len() <= max_bytes {
                buf.extend_from_slice(chunk);
            } else {
                overflow = true;
            }
            reader.consume(pos + 1);
            break;
        } else {
            let len = avail.len();
            if !overflow && buf.len() + len <= max_bytes {
                buf.extend_from_slice(avail);
            } else {
                overflow = true;
            }
            reader.consume(len);
        }
    }
    if overflow {
        return Ok(Some(Err("message exceeds 1 MiB limit")));
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(Some(Ok(s))),
        Err(_) => Ok(Some(Err("invalid utf-8"))),
    }
}

pub fn run_mcp_stdio(
    default_serial: Option<&str>,
    state_dir: Option<PathBuf>,
    lock_timeout: f64,
) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut out = stdout.lock();
    let mut session = McpSession::default();

    loop {
        let line_opt = match read_bounded_stdio_line(&mut reader, MAX_MCP_LINE_BYTES) {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => break,
        };
        let line = match line_opt {
            Ok(s) => s,
            Err(reason) => {
                let err_resp = rpc_error(Value::Null, -32700, format!("Parse error: {reason}"));
                if writeln!(out, "{err_resp}").is_err() || out.flush().is_err() {
                    break;
                }
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = rpc_error(Value::Null, -32700, format!("Parse error: {e}"));
                if writeln!(out, "{err_resp}").is_err() || out.flush().is_err() {
                    break;
                }
                continue;
            }
        };
        if let Some(resp) =
            session.handle_request(&req, default_serial, state_dir.as_deref(), lock_timeout)
            && (writeln!(out, "{resp}").is_err() || out.flush().is_err())
        {
            // Stop immediately on broken stdout so buffered requests cannot mutate the phone unseen.
            break;
        }
    }
    Ok(())
}
