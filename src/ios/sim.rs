#[cfg(target_os = "macos")]
use std::io::Write;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::errors::{PhontrolError, Result};

fn run_simctl(args: &[&str]) -> Result<Vec<u8>> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = args;
        Err(PhontrolError::device(
            "unsupported_platform",
            "iOS Simulators are only available on macOS with Xcode installed.",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("xcrun")
            .arg("simctl")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                PhontrolError::device(
                    "simctl_error",
                    format!("Failed to invoke xcrun simctl: {e}"),
                )
            })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(PhontrolError::device(
                "simctl_error",
                format!("xcrun simctl {} failed: {err}", args.join(" ")),
            ));
        }
        Ok(out.stdout)
    }
}

pub fn sim_screenshot_png(udid: &str) -> Result<Vec<u8>> {
    let tmp = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .map_err(|e| PhontrolError::new("io_error", format!("Failed creating temp PNG: {e}")))?;
    let p = tmp.path().to_string_lossy().to_string();
    let _ = run_simctl(&["io", udid, "screenshot", "--type=png", &p])?;
    std::fs::read(tmp.path()).map_err(|e| {
        PhontrolError::device(
            "screenshot_failed",
            format!("Failed reading Simulator screenshot: {e}"),
        )
    })
}

pub fn sim_app_launch(udid: &str, bundle_id: &str) -> Result<Value> {
    let out = run_simctl(&["launch", udid, bundle_id])?;
    let txt = String::from_utf8_lossy(&out).trim().to_string();
    Ok(json!({ "bundle_id": bundle_id, "output": txt }))
}

pub fn sim_app_stop(udid: &str, bundle_id: &str) -> Result<Value> {
    let _ = run_simctl(&["terminate", udid, bundle_id])?;
    Ok(json!({ "bundle_id": bundle_id, "stopped": true }))
}

pub fn sim_app_install(udid: &str, app_path: &Path) -> Result<Value> {
    let p = app_path.to_string_lossy();
    let _ = run_simctl(&["install", udid, &p])?;
    Ok(json!({ "path": p, "installed": true }))
}

pub fn sim_app_uninstall(udid: &str, bundle_id: &str) -> Result<Value> {
    let _ = run_simctl(&["uninstall", udid, bundle_id])?;
    Ok(json!({ "bundle_id": bundle_id, "uninstalled": true }))
}

pub fn sim_open_uri(udid: &str, uri: &str) -> Result<Value> {
    let _ = run_simctl(&["openurl", udid, uri])?;
    Ok(json!({ "uri": uri, "opened": true }))
}

pub fn sim_clipboard_get(udid: &str) -> Result<String> {
    let out = run_simctl(&["pbpaste", udid])?;
    Ok(String::from_utf8_lossy(&out).to_string())
}

pub fn sim_clipboard_set(udid: &str, text: &str) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (udid, text);
        Err(PhontrolError::device(
            "unsupported_platform",
            "iOS Simulators are only available on macOS with Xcode installed.",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("xcrun")
            .args(["simctl", "pbcopy", udid])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                PhontrolError::device(
                    "simctl_error",
                    format!("Failed to invoke simctl pbcopy: {e}"),
                )
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).map_err(|e| {
                PhontrolError::device(
                    "simctl_error",
                    format!("Failed writing clipboard text: {e}"),
                )
            })?;
        }
        let out = child.wait_with_output().map_err(|e| {
            PhontrolError::device("simctl_error", format!("simctl pbcopy wait failed: {e}"))
        })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(PhontrolError::device(
                "simctl_error",
                format!("simctl pbcopy failed: {err}"),
            ));
        }
        Ok(())
    }
}

pub fn sim_push_media(udid: &str, media_path: &Path) -> Result<Value> {
    let p = media_path.to_string_lossy();
    let _ = run_simctl(&["addmedia", udid, &p])?;
    Ok(json!({ "path": p, "added_to_photos": true }))
}

pub fn sim_list_apps(udid: &str) -> Result<Vec<String>> {
    let out = run_simctl(&["listapps", udid])?;
    let raw = String::from_utf8_lossy(&out);
    let mut bundles = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("CFBundleIdentifier = ") {
            let cleaned = rest
                .trim_end_matches(';')
                .trim()
                .trim_matches('"')
                .to_string();
            if !cleaned.is_empty() {
                bundles.push(cleaned);
            }
        }
    }
    bundles.sort();
    bundles.dedup();
    Ok(bundles)
}
