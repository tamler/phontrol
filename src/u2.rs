use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::adb::{AdbClient, quote_shell_arg};
use crate::errors::{PhontrolError, Result};
use crate::state::resolve_cache_dir;

pub const U2_PORT: u16 = 9008;
pub const U2_DEVICE_APK_PATH: &str = "/data/local/tmp/u2.apk";
pub const U2_IME_ID: &str = "com.github.uiautomator2/.AdbKeyboard";
pub const U2_APK_VERSION: &str = "0.5.3";
pub const U2_APK_URL: &str =
    "https://github.com/openatx/uiautomator2/releases/download/u2-0.5.3/u2.apk";
pub const U2_APK_SHA256: &str = "1804058062b1ff29e122e843ca39573ff74cf465f7b29610e2cd59493c1aa5d9";

const MAX_U2_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            PhontrolError::new("u2_http_error", "Malformed HTTP response from u2 server.")
        })?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("transfer-encoding")
            && v.to_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let body_raw = &raw[sep + 4..];
    if !chunked {
        return Ok((status, body_raw.to_vec()));
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body_raw.len() {
        let Some(crlf) = body_raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&body_raw[pos..pos + crlf]);
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(sz) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        let Some(sz_end) = pos.checked_add(crlf).and_then(|v| v.checked_add(2)) else {
            break;
        };
        pos = sz_end;
        if sz == 0 {
            break;
        }
        let Some(chunk_end) = pos.checked_add(sz) else {
            return Err(PhontrolError::new(
                "u2_http_error",
                "Chunk size overflow in u2 response.",
            ));
        };
        if chunk_end > body_raw.len() || out.len().saturating_add(sz) > MAX_U2_RESPONSE_BYTES {
            return Err(PhontrolError::new(
                "u2_http_error",
                "Truncated or oversized chunk in u2 response.",
            ));
        }
        out.extend_from_slice(&body_raw[pos..chunk_end]);
        pos = chunk_end.saturating_add(2);
    }
    Ok((status, out))
}

pub fn u2_http_request(
    adb: &dyn AdbClient,
    serial: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout_sec: f64,
) -> Result<Vec<u8>> {
    let mut stream = adb.connect_device_tcp(serial, U2_PORT, timeout_sec)?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{U2_PORT}\r\nUser-Agent: phontrol\r\nAccept-Encoding: \r\nConnection: close\r\n"
    );
    if let Some(b) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            b.len()
        ));
    } else {
        req.push_str("\r\n");
    }
    stream.write_all(req.as_bytes()).map_err(|e| {
        PhontrolError::new("u2_http_error", format!("Failed writing to u2 server: {e}"))
    })?;
    if let Some(b) = body {
        stream.write_all(b).map_err(|e| {
            PhontrolError::new(
                "u2_http_error",
                format!("Failed writing body to u2 server: {e}"),
            )
        })?;
    }
    let _ = stream.flush();

    let mut raw = Vec::new();
    let mut limited = stream.take((MAX_U2_RESPONSE_BYTES + 1) as u64);
    limited.read_to_end(&mut raw).map_err(|e| {
        PhontrolError::new(
            "u2_http_error",
            format!("Failed reading from u2 server: {e}"),
        )
    })?;
    if raw.len() > MAX_U2_RESPONSE_BYTES {
        return Err(PhontrolError::new(
            "u2_http_error",
            "u2 server response exceeded 32 MiB limit.",
        ));
    }
    let (status, resp_body) = parse_http_response(&raw)?;
    if status != 200 {
        return Err(PhontrolError::new(
            "u2_http_error",
            format!("u2 server returned HTTP {status}"),
        ));
    }
    Ok(resp_body)
}

pub fn u2_ping(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> bool {
    u2_http_request(adb, serial, "GET", "/ping", None, timeout_sec).is_ok()
}

pub fn u2_ensure_started(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> Result<bool> {
    if u2_ping(adb, serial, timeout_sec.min(1.5)) {
        return Ok(true);
    }
    let apk_path = std::env::var("U2_APK_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| U2_DEVICE_APK_PATH.to_string());
    let exists_cmd = format!(
        "test -s {} && echo YES || echo NO",
        quote_shell_arg(&apk_path)
    );
    if adb
        .shell_raw(serial, &exists_cmd, 4.0, false)?
        .stdout
        .trim()
        != "YES"
    {
        return Ok(false);
    }

    let inner = format!(
        "CLASSPATH={} exec app_process / com.github.uiautomator2.Console -p {}",
        quote_shell_arg(&apk_path),
        U2_PORT
    );
    let launch = format!(
        "(setsid sh -c {} </dev/null >/dev/null 2>&1 &)",
        quote_shell_arg(&inner)
    );
    let _ = adb.run(&["shell", "-n", &launch], Some(serial), 5.0, false);

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(1.0, 5.0));
    while Instant::now() < deadline {
        if u2_ping(adb, serial, 1.0) {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(false)
}

pub fn u2_jsonrpc(
    adb: &dyn AdbClient,
    serial: &str,
    method: &str,
    params: Value,
    timeout_sec: f64,
) -> Result<Value> {
    if !u2_ensure_started(adb, serial, timeout_sec.min(4.0))? {
        return Err(PhontrolError::new(
            "u2_unavailable",
            "On-device u2 helper is not running (run `phontrol setup` to install/start it).",
        ));
    }
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| PhontrolError::new("json_error", format!("Failed to encode JSON-RPC: {e}")))?;
    let resp_bytes = u2_http_request(adb, serial, "POST", "/jsonrpc/0", Some(&bytes), timeout_sec)?;
    let parsed: Value = serde_json::from_slice(&resp_bytes).map_err(|e| {
        PhontrolError::new("u2_rpc_error", format!("Invalid JSON-RPC response: {e}"))
    })?;
    if let Some(err) = parsed.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("JSON-RPC error");
        return Err(PhontrolError::new("u2_rpc_error", msg));
    }
    Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|e| {
        PhontrolError::new(
            "io_error",
            format!("Failed to read {}: {e}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn resolve_or_fetch_u2_apk(override_path: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        if !p.is_file() {
            return Err(PhontrolError::validation(
                "file_not_found",
                format!("Helper APK not found: {}", p.display()),
            ));
        }
        return Ok(p.to_path_buf());
    }
    if let Ok(env_p) = std::env::var("PHONTROL_HELPER_APK")
        && !env_p.trim().is_empty()
    {
        let p = PathBuf::from(env_p.trim());
        if !p.is_file() {
            return Err(PhontrolError::validation(
                "file_not_found",
                format!("PHONTROL_HELPER_APK not found: {}", p.display()),
            ));
        }
        return Ok(p);
    }

    let cache_dir = resolve_cache_dir();
    fs::create_dir_all(&cache_dir)
        .map_err(|e| PhontrolError::new("io_error", format!("Failed to create cache dir: {e}")))?;
    let cached = cache_dir.join(format!("u2-{U2_APK_VERSION}.apk"));
    if cached.is_file() && sha256_file(&cached).ok().as_deref() == Some(U2_APK_SHA256) {
        return Ok(cached);
    }

    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let tmp = cache_dir.join(format!(".u2-{U2_APK_VERSION}.{}.tmp", std::process::id()));
    let status = Command::new(curl_bin)
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "-fsSL",
            "--max-time",
            "60",
            "-o",
        ])
        .arg(&tmp)
        .arg(U2_APK_URL)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            PhontrolError::new(
                "setup_failed",
                format!("Failed to run curl to fetch u2.apk: {e}"),
            )
        })?;
    if !status.status.success() {
        let _ = fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&status.stderr).trim().to_string();
        return Err(PhontrolError::new(
            "setup_failed",
            format!("Failed to download u2.apk ({U2_APK_URL}): {err}"),
        ));
    }

    let actual_sha = sha256_file(&tmp)?;
    if actual_sha != U2_APK_SHA256 {
        let _ = fs::remove_file(&tmp);
        return Err(PhontrolError::new(
            "checksum_mismatch",
            format!("SHA-256 mismatch for u2.apk: expected {U2_APK_SHA256}, got {actual_sha}"),
        ));
    }
    fs::rename(&tmp, &cached).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        PhontrolError::new("io_error", format!("Failed to store cached u2.apk: {e}"))
    })?;
    Ok(cached)
}

pub fn setup_device_helper(
    adb: &dyn AdbClient,
    serial: &str,
    apk_override: Option<&Path>,
) -> Result<Value> {
    let local_apk = resolve_or_fetch_u2_apk(apk_override)?;
    let remote_apk = std::env::var("U2_APK_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| U2_DEVICE_APK_PATH.to_string());
    adb.push_file(serial, &local_apk, &remote_apk, 60.0)?;
    let local_str = local_apk.to_string_lossy();
    let install_out = adb
        .run(
            &["install", "-r", "-g", &local_str],
            Some(serial),
            120.0,
            true,
        )?
        .stdout
        .trim()
        .to_string();
    let started = u2_ensure_started(adb, serial, 5.0)?;
    Ok(json!({
        "local_apk": local_apk.to_string_lossy(),
        "remote_apk": remote_apk,
        "sha256": sha256_file(&local_apk)?,
        "install_output": install_out,
        "u2_server_running": started,
        "ime_id": U2_IME_ID,
    }))
}
