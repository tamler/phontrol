use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::adb::{validate_device_path, validate_package_name, validate_uri};
use crate::conditions::{NET_MODES, battery_reset, battery_set, battery_status_code, net_set};
use crate::driver::{PhoneDriver, Target, parse_coord, parse_target};
use crate::errors::{PhontrolError, Result};
use crate::intents::{share_content_with_component, validate_component_name};
use crate::popups::{MAX_DIALOGS_CAP, dismiss_popups};
use crate::vision::{MAX_GRID_STEP, MIN_GRID_STEP, parse_crop_rect, parse_scales};

pub const MAX_BATCH_STEPS: usize = 100;
pub const MAX_STEP_SLEEP_SEC: f64 = 30.0;
pub const MAX_TOTAL_SLEEP_SEC: f64 = 60.0;

const ALLOWED_ACTIONS: &[&str] = &[
    "tap",
    "tap_text",
    "hold",
    "swipe",
    "drag",
    "scroll",
    "scroll_to",
    "type",
    "key",
    "open",
    "share",
    "wait",
    "assert",
    "sleep",
    "screen",
    "shot",
    "find_image",
    "popup_dismiss",
    "net",
    "battery",
    "app_launch",
    "app_stop",
];

fn require_str<'a>(idx: usize, step: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    let action = step.get("action").and_then(Value::as_str).unwrap_or("?");
    match step.get(key).and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s),
        _ => Err(PhontrolError::validation(
            "invalid_batch_step",
            format!("Step {idx} ({action}) requires non-empty string {key:?}."),
        )),
    }
}

fn check_bools(idx: usize, step: &Map<String, Value>, keys: &[&str]) -> Result<()> {
    for &k in keys {
        if let Some(v) = step.get(k)
            && !v.is_boolean()
        {
            return Err(PhontrolError::validation(
                "invalid_batch_step",
                format!("Step {idx}: {k:?} must be a boolean."),
            ));
        }
    }
    Ok(())
}

fn get_strict_i64(val: &Value) -> Option<i64> {
    if val.is_boolean() {
        return None;
    }
    val.as_i64()
}

fn get_finite_f64(val: &Value) -> Option<f64> {
    if val.is_boolean() {
        return None;
    }
    val.as_f64().filter(|f| f.is_finite())
}

fn validate_step(idx: usize, action: &str, step: &Map<String, Value>) -> Result<f64> {
    match action {
        "tap" => {
            parse_target(require_str(idx, step, "target")?)?;
            check_bools(idx, step, &["double", "verify", "strict_bounds"])?;
            if let Some(v) = step.get("long_ms")
                && !v.is_null()
                && get_strict_i64(v)
                    .map(|n| !(50..=600_000).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: long_ms must be int in 50..=600000."),
                ));
            }
        }
        "hold" => {
            parse_target(require_str(idx, step, "target")?)?;
            check_bools(idx, step, &["verify", "strict_bounds"])?;
            if let Some(v) = step.get("ms")
                && get_strict_i64(v)
                    .map(|n| !(50..=600_000).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: ms must be int in 50..=600000."),
                ));
            }
        }
        "tap_text" => {
            require_str(idx, step, "query")?;
            check_bools(idx, step, &["exact", "ocr", "ocr_fallback", "double"])?;
            if let Some(v) = step.get("index")
                && !v.is_null()
                && get_strict_i64(v).map(|n| n < 0).unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: index must be int >= 0."),
                ));
            }
            if let Some(v) = step.get("long_ms")
                && !v.is_null()
                && get_strict_i64(v)
                    .map(|n| !(50..=600_000).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: long_ms must be int in 50..=600000."),
                ));
            }
        }
        "swipe" | "drag" => {
            parse_coord(require_str(idx, step, "start")?)?;
            parse_coord(require_str(idx, step, "end")?)?;
            if let Some(v) = step.get("ms")
                && get_strict_i64(v)
                    .map(|n| !(10..=600_000).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: ms must be int in 10..=600000."),
                ));
            }
        }
        "scroll" => {
            let dir = require_str(idx, step, "direction")?;
            if !matches!(dir, "up" | "down" | "left" | "right") {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: invalid scroll direction {dir:?}."),
                ));
            }
            if let Some(v) = step.get("distance") {
                let d = get_finite_f64(v);
                if d.map(|x| !(0.1..=0.9).contains(&x)).unwrap_or(true) {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: distance must be in 0.1..0.9."),
                    ));
                }
            }
            if let Some(v) = step.get("ms")
                && get_strict_i64(v)
                    .map(|n| !(10..=600_000).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: ms must be int in 10..=600000."),
                ));
            }
        }
        "scroll_to" => {
            require_str(idx, step, "query")?;
            check_bools(idx, step, &["exact", "ocr", "tap"])?;
            if let Some(v) = step.get("direction") {
                let d = v.as_str().unwrap_or("");
                if !matches!(d, "up" | "down" | "left" | "right") {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (scroll_to): invalid direction {d:?}."),
                    ));
                }
            }
            if let Some(v) = step.get("max_scrolls")
                && get_strict_i64(v)
                    .map(|n| !(0..=30).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (scroll_to): max_scrolls must be int in 0..=30."),
                ));
            }
            if let Some(v) = step.get("distance")
                && get_finite_f64(v)
                    .map(|d| !(0.1..=0.9).contains(&d))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (scroll_to): distance must be in 0.1..=0.9."),
                ));
            }
        }
        "assert" => {
            check_bools(idx, step, &["unlocked", "ocr"])?;
            let check_str_list = |key: &str| -> Result<usize> {
                match step.get(key) {
                    None | Some(Value::Null) => Ok(0),
                    Some(Value::String(s)) if !s.trim().is_empty() => Ok(1),
                    Some(Value::Array(arr)) => {
                        if arr.len() > 20 {
                            return Err(PhontrolError::validation(
                                "invalid_batch_step",
                                format!("Step {idx} (assert): {key:?} max 20 items."),
                            ));
                        }
                        for item in arr {
                            if item.as_str().map(|s| s.trim().is_empty()).unwrap_or(true) {
                                return Err(PhontrolError::validation(
                                    "invalid_batch_step",
                                    format!(
                                        "Step {idx} (assert): {key:?} entries must be non-empty strings."
                                    ),
                                ));
                            }
                        }
                        Ok(arr.len())
                    }
                    _ => Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!(
                            "Step {idx} (assert): {key:?} must be a non-empty string or string array."
                        ),
                    )),
                }
            };
            let t_cnt = check_str_list("text")?;
            let g_cnt = check_str_list("gone")?;
            for pk in ["pkg", "not_pkg"] {
                if let Some(v) = step.get(pk)
                    && !v.is_null()
                {
                    let p = v.as_str().ok_or_else(|| {
                        PhontrolError::validation(
                            "invalid_batch_step",
                            format!("Step {idx} (assert): {pk:?} must be string."),
                        )
                    })?;
                    validate_package_name(p)?;
                }
            }
            if let (Some(p), Some(np)) = (
                step.get("pkg").and_then(Value::as_str),
                step.get("not_pkg").and_then(Value::as_str),
            ) && p == np
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (assert): 'pkg' and 'not_pkg' cannot be identical."),
                ));
            }
            let unlocked = step
                .get("unlocked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_pkg = step.get("pkg").and_then(Value::as_str).is_some()
                || step.get("not_pkg").and_then(Value::as_str).is_some();
            if t_cnt == 0 && g_cnt == 0 && !has_pkg && !unlocked {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (assert) requires at least one predicate."),
                ));
            }
        }
        "type" => {
            if !step.get("text").map(Value::is_string).unwrap_or(false) {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (type) requires string 'text'."),
                ));
            }
            check_bools(
                idx,
                step,
                &["clear", "enter", "verify", "allow_ascii_fallback"],
            )?;
            if let Some(v) = step.get("ref")
                && !v.is_null()
            {
                let s = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: 'ref' must be a string."),
                    )
                })?;
                if !matches!(parse_target(s)?, Target::Ref(_)) {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!(
                            "Step {idx} (type): 'ref' must be an element ref like '1.4', not coordinates."
                        ),
                    ));
                }
            }
        }
        "key" => {
            require_str(idx, step, "key")?;
        }
        "open" => {
            validate_uri(require_str(idx, step, "uri")?)?;
            if let Some(v) = step.get("component")
                && !v.is_null()
            {
                let c = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (share): 'component' must be string."),
                    )
                })?;
                validate_component_name(c)?;
            }
            if let Some(v) = step.get("mime")
                && !v.is_null()
            {
                let m = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (open): 'mime' must be string."),
                    )
                })?;
                if m.contains('\0') || m.contains('\r') || m.contains('\n') {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (open): invalid 'mime'."),
                    ));
                }
            }
            if let Some(v) = step.get("pkg")
                && !v.is_null()
            {
                let p = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (open): 'pkg' must be string."),
                    )
                })?;
                validate_package_name(p)?;
            }
        }
        "share" => {
            check_bools(idx, step, &["overwrite"])?;
            let f_val = step.get("file").filter(|v| !v.is_null());
            let t_val = step.get("text").filter(|v| !v.is_null());
            if let Some(fv) = f_val
                && fv.as_str().map(str::is_empty).unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (share): 'file' must be non-empty string."),
                ));
            }
            if let Some(tv) = t_val
                && !tv.is_string()
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (share): 'text' must be string."),
                ));
            }
            if f_val.is_none()
                && t_val
                    .and_then(Value::as_str)
                    .map(str::is_empty)
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (share) requires 'file' and/or 'text'."),
                ));
            }
            if let Some(v) = step.get("component")
                && !v.is_null()
            {
                let c = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (share): 'component' must be string."),
                    )
                })?;
                validate_component_name(c)?;
            }
            if let Some(v) = step.get("mime")
                && !v.is_null()
            {
                let m = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (share): 'mime' must be string."),
                    )
                })?;
                if m.contains('\0') || m.contains('\r') || m.contains('\n') {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (share): invalid 'mime'."),
                    ));
                }
            }
            if let Some(v) = step.get("remote")
                && !v.is_null()
            {
                let r = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (share): 'remote' must be string."),
                    )
                })?;
                validate_device_path(r)?;
            }
            if let Some(v) = step.get("to")
                && !v.is_null()
            {
                let p = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (share): 'to' must be string."),
                    )
                })?;
                validate_package_name(p)?;
            }
        }
        "wait" => {
            check_bools(
                idx,
                step,
                &["settle", "stable_frame", "change", "ocr", "allow_blank"],
            )?;
            if step.get("change").and_then(Value::as_bool).unwrap_or(false)
                && step
                    .get("stable_frame")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (wait): cannot combine 'change' and 'stable_frame'."),
                ));
            }
            for sk in ["text", "gone", "pkg", "not_pkg", "crop"] {
                if let Some(v) = step.get(sk)
                    && !v.is_null()
                    && v.as_str().map(str::is_empty).unwrap_or(true)
                {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (wait): {sk:?} must be non-empty string."),
                    ));
                }
            }
            let any_text_len = match step.get("any_text") {
                None | Some(Value::Null) => 0,
                Some(Value::Array(arr)) => {
                    if arr.len() > 20 {
                        return Err(PhontrolError::validation(
                            "invalid_batch_step",
                            format!("Step {idx} (wait): 'any_text' max 20 entries."),
                        ));
                    }
                    for item in arr {
                        if item.as_str().map(|s| s.trim().is_empty()).unwrap_or(true) {
                            return Err(PhontrolError::validation(
                                "invalid_batch_step",
                                format!(
                                    "Step {idx} (wait): 'any_text' entries must be non-empty strings."
                                ),
                            ));
                        }
                    }
                    arr.len()
                }
                _ => {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (wait): 'any_text' must be an array of strings."),
                    ));
                }
            };
            if let Some(c) = step.get("crop").and_then(Value::as_str) {
                parse_crop_rect(c, 100_000, 100_000)?;
            }
            if let Some(p) = step.get("pkg").and_then(Value::as_str) {
                validate_package_name(p)?;
            }
            if let Some(np) = step.get("not_pkg").and_then(Value::as_str) {
                validate_package_name(np)?;
            }
            if let (Some(p), Some(np)) = (
                step.get("pkg").and_then(Value::as_str),
                step.get("not_pkg").and_then(Value::as_str),
            ) && p == np
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (wait): 'pkg' and 'not_pkg' cannot be identical."),
                ));
            }
            let has_pred = ["text", "gone", "pkg", "not_pkg"].iter().any(|k| {
                step.get(*k)
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            }) || any_text_len > 0
                || ["settle", "stable_frame", "change"]
                    .iter()
                    .any(|k| step.get(*k).and_then(Value::as_bool).unwrap_or(false));
            if !has_pred {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (wait) requires at least one predicate."),
                ));
            }
            if let Some(v) = step.get("samples")
                && get_strict_i64(v).map(|n| n < 1).unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: samples must be int >= 1."),
                ));
            }
            if let Some(v) = step.get("threshold")
                && get_finite_f64(v).map(|f| f <= 0.0).unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: threshold must be positive finite number."),
                ));
            }
            if let Some(v) = step.get("interval")
                && get_finite_f64(v)
                    .map(|f| !(0.005..=60.0).contains(&f))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: interval must be in 0.005..=60."),
                ));
            }
            if let Some(v) = step.get("timeout")
                && get_finite_f64(v)
                    .map(|f| !(0.01..=3600.0).contains(&f))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: timeout must be in 0.01..=3600."),
                ));
            }
        }
        "sleep" => {
            let secs = step
                .get("seconds")
                .and_then(get_finite_f64)
                .ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (sleep) requires finite 'seconds'."),
                    )
                })?;
            if !(0.0..=MAX_STEP_SLEEP_SEC).contains(&secs) {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (sleep) seconds must be in 0..={MAX_STEP_SLEEP_SEC}."),
                ));
            }
            return Ok(secs);
        }
        "screen" => {
            check_bools(idx, step, &["diff", "ocr", "ocr_auto", "all"])?;
            if let Some(v) = step.get("max_elements")
                && get_strict_i64(v).map(|n| n < 1).unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: max_elements must be int >= 1."),
                ));
            }
        }
        "shot" => {
            require_str(idx, step, "path")?;
            check_bools(idx, step, &["raw", "annotate", "ocr", "grid"])?;
            let raw = step.get("raw").and_then(Value::as_bool).unwrap_or(false);
            let has_ov = step
                .get("annotate")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || step.get("grid").and_then(Value::as_bool).unwrap_or(false)
                || step.get("crop").map(|v| !v.is_null()).unwrap_or(false);
            if raw && has_ov {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx} (shot): 'raw' incompatible with overlays/crop."),
                ));
            }
            if let Some(v) = step.get("max_dim")
                && get_strict_i64(v).map(|n| n < 0).unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: max_dim must be int >= 0."),
                ));
            }
            if let Some(v) = step.get("quality")
                && get_strict_i64(v)
                    .map(|n| !(1..=95).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: quality must be int in 1..95."),
                ));
            }
            if let Some(v) = step.get("grid_step")
                && get_strict_i64(v)
                    .map(|n| !(MIN_GRID_STEP as i64..=MAX_GRID_STEP as i64).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: invalid grid_step."),
                ));
            }
            if let Some(v) = step.get("crop")
                && !v.is_null()
            {
                let c = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: crop must be string."),
                    )
                })?;
                parse_crop_rect(c, 100_000, 100_000)?;
            }
        }
        "find_image" => {
            require_str(idx, step, "template")?;
            check_bools(idx, step, &["tap", "allow_miss"])?;
            if let Some(v) = step.get("threshold")
                && get_finite_f64(v)
                    .map(|f| !(0.1..=1.0).contains(&f))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: threshold must be in 0.1..1.0."),
                ));
            }
            if let Some(v) = step.get("crop")
                && !v.is_null()
            {
                let c = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: crop must be string."),
                    )
                })?;
                parse_crop_rect(c, 100_000, 100_000)?;
            }
            if let Some(v) = step.get("scales")
                && !v.is_null()
            {
                let s = v.as_str().ok_or_else(|| {
                    PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: scales must be string."),
                    )
                })?;
                parse_scales(s)?;
            }
            if let Some(v) = step.get("long_ms")
                && !v.is_null()
                && get_strict_i64(v)
                    .map(|n| !(50..=600_000).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: long_ms must be int in 50..=600000."),
                ));
            }
        }
        "popup_dismiss" => {
            check_bools(idx, step, &["dry_run"])?;
            if let Some(v) = step.get("policy")
                && !matches!(v.as_str(), Some("allow" | "deny" | "dismiss"))
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: invalid popup policy."),
                ));
            }
            if let Some(v) = step.get("max")
                && get_strict_i64(v)
                    .map(|n| !(1..=MAX_DIALOGS_CAP as i64).contains(&n))
                    .unwrap_or(true)
            {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: invalid max."),
                ));
            }
        }
        "net" => {
            let m = require_str(idx, step, "mode")?.to_lowercase();
            if !NET_MODES.contains(&m.as_str()) {
                return Err(PhontrolError::validation(
                    "invalid_batch_step",
                    format!("Step {idx}: invalid net mode {m:?}."),
                ));
            }
            check_bools(idx, step, &["force"])?;
        }
        "battery" => {
            check_bools(idx, step, &["reset", "unplug"])?;
            if !step.get("reset").and_then(Value::as_bool).unwrap_or(false) {
                let lvl = step.get("level").filter(|v| !v.is_null());
                let st = step.get("status").filter(|v| !v.is_null());
                let unplug = step.get("unplug").and_then(Value::as_bool).unwrap_or(false);
                if lvl.is_none() && st.is_none() && !unplug {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx} (battery) requires reset, level, status, or unplug."),
                    ));
                }
                if let Some(lv) = lvl
                    && get_strict_i64(lv)
                        .map(|n| !(0..=100).contains(&n))
                        .unwrap_or(true)
                {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: battery level must be 0..100."),
                    ));
                }
                if let Some(sv) = st
                    && sv
                        .as_str()
                        .and_then(|s| battery_status_code(&s.to_lowercase()))
                        .is_none()
                {
                    return Err(PhontrolError::validation(
                        "invalid_batch_step",
                        format!("Step {idx}: invalid battery status."),
                    ));
                }
            }
        }
        "app_launch" | "app_stop" => {
            validate_package_name(require_str(idx, step, "package")?)?;
        }
        _ => {}
    }
    Ok(0.0)
}

pub fn parse_batch_document(raw_text: &str) -> Result<Vec<Map<String, Value>>> {
    let loaded: Value = serde_json::from_str(raw_text).map_err(|e| {
        PhontrolError::validation("invalid_batch_json", format!("Invalid batch JSON: {e}"))
    })?;

    let steps_raw = if let Some(arr) = loaded.as_array() {
        arr
    } else if let Some(arr) = loaded.get("steps").and_then(Value::as_array) {
        arr
    } else {
        return Err(PhontrolError::validation(
            "invalid_batch_schema",
            "Batch input must be a JSON list or {'steps': [...]}.",
        ));
    };

    if steps_raw.is_empty() {
        return Err(PhontrolError::validation(
            "invalid_batch_schema",
            "Batch must contain at least 1 step.",
        ));
    }
    if steps_raw.len() > MAX_BATCH_STEPS {
        return Err(PhontrolError::validation(
            "batch_too_large",
            format!("Batch exceeds maximum of {MAX_BATCH_STEPS} steps."),
        ));
    }

    let mut validated = Vec::with_capacity(steps_raw.len());
    let mut total_sleep = 0.0f64;
    for (idx, item) in steps_raw.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(PhontrolError::validation(
                "invalid_batch_step",
                format!("Step {idx} must be a JSON object."),
            ));
        };
        let Some(action) = obj.get("action").and_then(Value::as_str) else {
            return Err(PhontrolError::validation(
                "invalid_batch_action",
                format!("Step {idx} missing string 'action'."),
            ));
        };
        if !ALLOWED_ACTIONS.contains(&action) {
            return Err(PhontrolError::validation(
                "invalid_batch_action",
                format!("Step {idx} has unsupported action {action:?}."),
            ));
        }
        total_sleep += validate_step(idx, action, obj)?;
        if total_sleep > MAX_TOTAL_SLEEP_SEC {
            return Err(PhontrolError::validation(
                "batch_sleep_limit",
                format!("Total batch sleep exceeds {MAX_TOTAL_SLEEP_SEC:.0}s cap."),
            ));
        }
        validated.push(obj.clone());
    }
    Ok(validated)
}

fn dispatch_step(driver: &PhoneDriver<'_>, step: &Map<String, Value>) -> Result<Value> {
    let action = step["action"].as_str().unwrap_or("");
    match action {
        "tap" => driver.tap(
            step["target"].as_str().unwrap(),
            step.get("long_ms")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            step.get("double").and_then(Value::as_bool).unwrap_or(false),
            step.get("verify").and_then(Value::as_bool).unwrap_or(true),
            step.get("strict_bounds")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        "hold" => driver.hold(
            step["target"].as_str().unwrap(),
            step.get("ms").and_then(Value::as_u64).unwrap_or(1000) as u32,
            step.get("verify").and_then(Value::as_bool).unwrap_or(true),
            step.get("strict_bounds")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        "tap_text" => {
            let ocr_mode = if step.get("ocr").and_then(Value::as_bool).unwrap_or(false) {
                "on"
            } else if step
                .get("ocr_fallback")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "fallback"
            } else {
                "off"
            };
            driver.tap_text(
                step["query"].as_str().unwrap(),
                step.get("exact").and_then(Value::as_bool).unwrap_or(false),
                ocr_mode,
                step.get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
                step.get("long_ms")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                step.get("double").and_then(Value::as_bool).unwrap_or(false),
            )
        }
        "swipe" | "drag" => {
            let def = if action == "swipe" { 300 } else { 650 };
            driver.swipe(
                step["start"].as_str().unwrap(),
                step["end"].as_str().unwrap(),
                step.get("ms").and_then(Value::as_u64).unwrap_or(def) as u32,
            )
        }
        "scroll" => driver.scroll(
            step["direction"].as_str().unwrap(),
            step.get("distance").and_then(Value::as_f64).unwrap_or(0.6),
            step.get("ms").and_then(Value::as_u64).unwrap_or(350) as u32,
        ),
        "type" => driver.type_text(
            step["text"].as_str().unwrap(),
            step.get("ref").and_then(Value::as_str),
            step.get("clear").and_then(Value::as_bool).unwrap_or(false),
            step.get("enter").and_then(Value::as_bool).unwrap_or(false),
            step.get("verify").and_then(Value::as_bool).unwrap_or(true),
            step.get("allow_ascii_fallback")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        "key" => driver.press_key(step["key"].as_str().unwrap()),
        "open" => {
            let uri = step["uri"].as_str().unwrap();
            let out = driver.adb.open_uri(
                &driver.device.serial,
                uri,
                step.get("mime").and_then(Value::as_str),
                step.get("pkg").and_then(Value::as_str),
                15.0,
            )?;
            Ok(json!({ "uri": uri, "output": out }))
        }
        "share" => share_content_with_component(
            driver.adb,
            &driver.device.serial,
            step.get("file").and_then(Value::as_str).map(Path::new),
            step.get("text").and_then(Value::as_str),
            step.get("to").and_then(Value::as_str),
            step.get("component").and_then(Value::as_str),
            step.get("mime").and_then(Value::as_str),
            step.get("remote").and_then(Value::as_str),
            step.get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            6.0,
            15.0,
        ),
        "scroll_to" => driver.scroll_to(
            step["query"].as_str().unwrap(),
            step.get("direction")
                .and_then(Value::as_str)
                .unwrap_or("down"),
            step.get("max_scrolls").and_then(Value::as_u64).unwrap_or(6) as usize,
            step.get("distance").and_then(Value::as_f64).unwrap_or(0.6),
            step.get("exact").and_then(Value::as_bool).unwrap_or(false),
            step.get("ocr").and_then(Value::as_bool).unwrap_or(false),
            step.get("tap").and_then(Value::as_bool).unwrap_or(false),
        ),
        "assert" => {
            let extract_list = |key: &str| -> Vec<String> {
                match step.get(key) {
                    Some(Value::String(s)) => vec![s.clone()],
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect(),
                    _ => Vec::new(),
                }
            };
            let texts = extract_list("text");
            let gones = extract_list("gone");
            let res = driver.assert_state(
                &texts,
                &gones,
                step.get("pkg").and_then(Value::as_str),
                step.get("not_pkg").and_then(Value::as_str),
                step.get("unlocked")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                step.get("ocr").and_then(Value::as_bool).unwrap_or(false),
            )?;
            if res["passed"].as_bool() != Some(true) {
                let reasons: Vec<&str> = res["failed_checks"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                return Err(PhontrolError::validation(
                    "assertion_failed",
                    format!("Assertion failed: {}", reasons.join("; ")),
                )
                .with_data(res));
            }
            Ok(res)
        }
        "wait" => {
            let any_text: Vec<String> = step
                .get("any_text")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            driver.wait_for_extended(
                step.get("text").and_then(Value::as_str),
                &any_text,
                step.get("gone").and_then(Value::as_str),
                step.get("pkg").and_then(Value::as_str),
                step.get("not_pkg").and_then(Value::as_str),
                step.get("settle").and_then(Value::as_bool).unwrap_or(false),
                step.get("stable_frame")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                step.get("change").and_then(Value::as_bool).unwrap_or(false),
                step.get("crop").and_then(Value::as_str),
                step.get("ocr").and_then(Value::as_bool).unwrap_or(false),
                step.get("allow_blank")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                step.get("samples").and_then(Value::as_u64).unwrap_or(3) as usize,
                step.get("threshold").and_then(Value::as_f64).unwrap_or(1.5),
                step.get("interval").and_then(Value::as_f64).unwrap_or(0.3),
                step.get("timeout").and_then(Value::as_f64).unwrap_or(30.0),
            )
        }
        "sleep" => {
            let secs = step["seconds"].as_f64().unwrap_or(0.0);
            thread::sleep(Duration::from_secs_f64(secs));
            Ok(json!({ "slept_sec": secs }))
        }
        "screen" => {
            let ocr_mode = if step.get("ocr").and_then(Value::as_bool).unwrap_or(false) {
                "on"
            } else if step
                .get("ocr_auto")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "auto"
            } else {
                "off"
            };
            let max_el = if step.get("all").and_then(Value::as_bool).unwrap_or(false) {
                None
            } else {
                Some(
                    step.get("max_elements")
                        .and_then(Value::as_u64)
                        .unwrap_or(120) as usize,
                )
            };
            driver.capture_screen(
                step.get("diff").and_then(Value::as_bool).unwrap_or(false),
                step.get("session")
                    .and_then(Value::as_str)
                    .unwrap_or("default"),
                ocr_mode,
                max_el,
                Some(80),
                false,
                None,
            )
        }
        "shot" => {
            let res = driver.capture_shot(
                Path::new(step["path"].as_str().unwrap()),
                step.get("max_dim").and_then(Value::as_u64).unwrap_or(1280) as u32,
                step.get("quality").and_then(Value::as_u64).unwrap_or(80) as u8,
                step.get("raw").and_then(Value::as_bool).unwrap_or(false),
                step.get("annotate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                step.get("ocr").and_then(Value::as_bool).unwrap_or(false),
                step.get("grid").and_then(Value::as_bool).unwrap_or(false),
                step.get("grid_step").and_then(Value::as_u64).unwrap_or(200) as u32,
                step.get("crop").and_then(Value::as_str),
            )?;
            Ok(res.to_json())
        }
        "find_image" => {
            let scales = match step.get("scales").and_then(Value::as_str) {
                Some(s) => parse_scales(s)?,
                None => vec![1.0],
            };
            let res = driver.find_image(
                Path::new(step["template"].as_str().unwrap()),
                step.get("threshold")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.85),
                step.get("crop").and_then(Value::as_str),
                &scales,
                step.get("tap").and_then(Value::as_bool).unwrap_or(false),
                step.get("long_ms")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
            )?;
            let found = res.get("found").and_then(Value::as_bool).unwrap_or(false);
            let allow_miss = step
                .get("allow_miss")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !found && !allow_miss {
                return Err(PhontrolError::new(
                    "image_not_found",
                    format!(
                        "Template {} not found (best score={} < {}).",
                        step["template"].as_str().unwrap_or(""),
                        res["score"],
                        res["threshold"]
                    ),
                ));
            }
            Ok(res)
        }
        "popup_dismiss" => dismiss_popups(
            driver,
            step.get("policy")
                .and_then(Value::as_str)
                .unwrap_or("allow"),
            step.get("max").and_then(Value::as_u64).unwrap_or(3) as usize,
            step.get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            0.45,
        ),
        "net" => net_set(
            driver.adb,
            &driver.device.serial,
            step["mode"].as_str().unwrap(),
            step.get("force").and_then(Value::as_bool).unwrap_or(false),
            10.0,
        ),
        "battery" => {
            if step.get("reset").and_then(Value::as_bool).unwrap_or(false) {
                battery_reset(driver.adb, &driver.device.serial, 8.0)
            } else {
                battery_set(
                    driver.adb,
                    &driver.device.serial,
                    step.get("level").and_then(Value::as_u64).map(|v| v as u8),
                    step.get("status").and_then(Value::as_str),
                    step.get("unplug").and_then(Value::as_bool).unwrap_or(false),
                    8.0,
                )
            }
        }
        "app_launch" => driver.app_launch(step["package"].as_str().unwrap()),
        "app_stop" => driver.app_stop(step["package"].as_str().unwrap()),
        other => Err(PhontrolError::validation(
            "invalid_batch_action",
            format!("Unsupported batch action: {other:?}"),
        )),
    }
}

pub fn execute_batch(
    driver: &PhoneDriver<'_>,
    steps: &[Map<String, Value>],
    continue_on_error: bool,
) -> (Value, i32) {
    let mut results = Vec::with_capacity(steps.len());
    let mut first_exit_code = 0i32;
    let mut failed_count = 0usize;

    for (idx, step) in steps.iter().enumerate() {
        let action = step["action"].as_str().unwrap_or("");
        match dispatch_step(driver, step) {
            Ok(data) => {
                results.push(json!({ "index": idx, "action": action, "ok": true, "data": data }))
            }
            Err(err) => {
                failed_count += 1;
                if first_exit_code == 0 {
                    first_exit_code = err.exit_code;
                }
                let mut entry = json!({
                    "index": idx,
                    "action": action,
                    "ok": false,
                    "error": { "code": err.code, "message": err.message },
                });
                if let Some(d) = err.data {
                    entry["data"] = d;
                }
                results.push(entry);
                if !continue_on_error {
                    break;
                }
            }
        }
    }

    let report = json!({
        "total": steps.len(),
        "executed": results.len(),
        "failed": failed_count,
        "continue_on_error": continue_on_error,
        "steps": results,
    });
    (report, first_exit_code)
}
