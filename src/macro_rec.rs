use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::batch::{MAX_BATCH_STEPS, execute_batch, parse_batch_document};
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::state::{DeviceStateStore, atomic_write_json, unix_secs_f64};

pub const MACRO_SCHEMA_VERSION: u32 = 1;

pub fn macro_start(store: &DeviceStateStore, out_path: &Path, overwrite: bool) -> Result<Value> {
    if let Some(existing) = store.load_macro() {
        return Err(PhontrolError::new(
            "macro_already_active",
            format!(
                "Macro recording is already active ({}). Run `phontrol macro stop` (or `--discard`) first.",
                existing
                    .get("output_path")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ),
        ));
    }
    let resolved = if out_path.is_absolute() {
        out_path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(out_path)
    };
    if resolved.exists() && !overwrite {
        return Err(PhontrolError::validation(
            "file_exists",
            format!(
                "Macro file already exists: {}. Pass --overwrite to replace it.",
                resolved.display()
            ),
        ));
    }
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to create dir: {e}")))?;
    }
    let journal = json!({
        "schema_version": MACRO_SCHEMA_VERSION,
        "output_path": resolved.to_string_lossy(),
        "overwrite": overwrite,
        "started_at": unix_secs_f64(),
        "steps": [],
        "dropped_steps": 0,
    });
    store.save_macro(&journal)?;
    Ok(json!({
        "recording": true,
        "output_path": resolved.to_string_lossy(),
        "step_count": 0,
    }))
}

pub fn macro_record_step(store: &DeviceStateStore, step: Value) -> Result<bool> {
    let Some(mut journal) = store.load_macro() else {
        return Ok(false);
    };
    let mut steps = journal
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if steps.len() >= MAX_BATCH_STEPS {
        let dropped = journal
            .get("dropped_steps")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        journal["dropped_steps"] = json!(dropped);
        store.save_macro(&journal)?;
        eprintln!(
            "Warning: macro reached {MAX_BATCH_STEPS}-step cap; step not recorded (dropped={dropped})."
        );
        return Ok(false);
    }
    steps.push(step);
    journal["steps"] = Value::Array(steps);
    store.save_macro(&journal)?;
    Ok(true)
}

pub fn macro_status(store: &DeviceStateStore) -> Value {
    let Some(journal) = store.load_macro() else {
        return json!({ "active": false });
    };
    let count = journal
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let dropped = journal
        .get("dropped_steps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "active": true,
        "output_path": journal.get("output_path"),
        "step_count": count,
        "dropped_steps": dropped,
        "truncated": dropped > 0,
        "started_at": journal.get("started_at"),
    })
}

pub fn macro_stop(
    store: &DeviceStateStore,
    discard: bool,
    overwrite: bool,
    allow_truncated: bool,
) -> Result<Value> {
    let Some(journal) = store.load_macro() else {
        return Err(PhontrolError::new(
            "no_active_macro",
            "No macro recording is active.",
        ));
    };
    let out_path = PathBuf::from(
        journal
            .get("output_path")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let steps = journal
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let dropped = journal
        .get("dropped_steps")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    if discard {
        store.clear_macro();
        return Ok(json!({
            "discarded": true,
            "output_path": out_path.to_string_lossy(),
            "step_count": steps.len(),
            "dropped_steps": dropped,
        }));
    }

    if steps.is_empty() {
        store.clear_macro();
        return Err(PhontrolError::validation(
            "empty_macro",
            "No steps were recorded before stopping. Journal cleared; nothing written.",
        ));
    }

    if dropped > 0 && !allow_truncated {
        return Err(PhontrolError::new(
            "macro_truncated",
            format!(
                "Macro hit the {MAX_BATCH_STEPS}-step limit and dropped {dropped} step(s). Pass --allow-truncated to save the first {MAX_BATCH_STEPS} steps or --discard to abandon."
            ),
        ));
    }

    let allow_overwrite = overwrite
        || journal
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if out_path.exists() && !allow_overwrite {
        return Err(PhontrolError::validation(
            "file_exists",
            format!(
                "Macro file now exists at {}. Pass --overwrite to replace it (recording preserved).",
                out_path.display()
            ),
        ));
    }

    let doc = json!({
        "schema_version": MACRO_SCHEMA_VERSION,
        "recorded_at": unix_secs_f64(),
        "steps": steps,
    });
    let serialized = serde_json::to_string(&doc)
        .map_err(|e| PhontrolError::new("json_error", format!("Serialize failed: {e}")))?;
    parse_batch_document(&serialized)?;
    atomic_write_json(&out_path, &doc)?;
    store.clear_macro();
    Ok(json!({
        "saved": true,
        "output_path": out_path.to_string_lossy(),
        "step_count": steps.len(),
        "dropped_steps": dropped,
    }))
}

pub fn macro_run(
    driver: Option<&PhoneDriver<'_>>,
    path: &Path,
    dry_run: bool,
    continue_on_error: bool,
) -> Result<(Value, i32)> {
    if !path.is_file() {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("Macro file not found: {}", path.display()),
        ));
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| PhontrolError::new("io_error", format!("Failed to read macro: {e}")))?;
    let steps = parse_batch_document(&raw)?;
    if dry_run {
        return Ok((
            json!({
                "dry_run": true,
                "path": path.to_string_lossy(),
                "step_count": steps.len(),
                "steps": steps,
            }),
            0,
        ));
    }
    let drv = driver.ok_or_else(|| {
        PhontrolError::new("missing_driver", "Device driver required to run macro.")
    })?;
    let (mut report, code) = execute_batch(drv, &steps, continue_on_error);
    report["path"] = json!(path.to_string_lossy());
    Ok((report, code))
}
