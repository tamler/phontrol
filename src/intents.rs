use std::path::Path;

use serde_json::{Value, json};

use crate::adb::{AdbClient, quote_shell_args, validate_package_name};
use crate::errors::{PhontrolError, Result};
use crate::media::{guess_mime, push_media};

#[allow(clippy::too_many_arguments)]
pub fn share_content(
    adb: &dyn AdbClient,
    serial: &str,
    file_path: Option<&Path>,
    text: Option<&str>,
    to_pkg: Option<&str>,
    mime: Option<&str>,
    remote_path: Option<&str>,
    overwrite: bool,
    index_timeout: f64,
    timeout_sec: f64,
) -> Result<Value> {
    if file_path.is_none() && text.map(str::is_empty).unwrap_or(true) {
        return Err(PhontrolError::validation(
            "missing_share_content",
            "Provide a file path and/or --text to share.",
        ));
    }
    if let Some(p) = to_pkg {
        validate_package_name(p)?;
    }
    if let Some(m) = mime
        && (m.contains('\0') || m.contains('\r') || m.contains('\n'))
    {
        return Err(PhontrolError::validation(
            "invalid_mime",
            format!("Invalid MIME type: {m:?}"),
        ));
    }

    let mut media_uri: Option<String> = None;
    let mut pushed_remote: Option<String> = None;
    let resolved_mime: String;

    if let Some(fp) = file_path {
        let pushed = push_media(adb, serial, fp, remote_path, true, overwrite, index_timeout)?;
        media_uri = pushed
            .get("media_uri")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        pushed_remote = pushed
            .get("remote_path")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        resolved_mime = mime
            .map(ToString::to_string)
            .or_else(|| {
                pushed
                    .get("mime")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| guess_mime(fp).to_string());
    } else {
        resolved_mime = mime.unwrap_or("text/plain").to_string();
    }

    let mut args: Vec<&str> = vec![
        "am",
        "start",
        "-a",
        "android.intent.action.SEND",
        "-t",
        &resolved_mime,
    ];
    let uri_ref = media_uri.as_deref();
    if let Some(u) = uri_ref {
        args.push("--eu");
        args.push("android.intent.extra.STREAM");
        args.push(u);
        args.push("--grant-read-uri-permission");
    }
    if let Some(t) = text
        && !t.is_empty()
    {
        args.push("--es");
        args.push("android.intent.extra.TEXT");
        args.push(t);
    }
    if let Some(p) = to_pkg {
        args.push("-p");
        args.push(p);
    }

    let proc = adb.shell_raw(serial, &quote_shell_args(&args), timeout_sec, false)?;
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
            "share_failed",
            format!(
                "ACTION_SEND intent failed: {}",
                if combined.is_empty() {
                    format!("exit {}", proc.returncode)
                } else {
                    combined
                }
            ),
        ));
    }

    Ok(json!({
        "shared": true,
        "to_package": to_pkg,
        "mime": resolved_mime,
        "media_uri": media_uri,
        "remote_path": pushed_remote,
        "text_chars": text.map(|t| t.chars().count()).unwrap_or(0),
        "output": combined,
    }))
}
