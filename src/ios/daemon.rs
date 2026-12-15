use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;

use crate::errors::{PhontrolError, Result};
use crate::ios::coredevice::CoreDeviceSession;
use crate::ios::{DevicePlatform, compute_ios_device_key};
use crate::state::{atomic_write_json_private, unix_secs_f64};

const DAEMON_IDLE_EXIT_SECS: u64 = 300;
const MAX_RPC_LINE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IosDaemonRecord {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub udid: String,
    pub started_at: f64,
}

pub fn daemon_record_path(state_dir: &Path, udid: &str) -> PathBuf {
    let key = compute_ios_device_key(udid, DevicePlatform::Ios);
    state_dir.join(format!("ios-daemon.{key}.json"))
}

fn generate_bearer_token() -> String {
    let bytes: [u8; 32] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Entry point for `phontrol __ios-daemon --udid <UDID> --state-dir <DIR>`.
/// Holds one warm CoreDevice/WDA session over loopback TCP authenticated by a
/// per-run 256-bit bearer token, working identically on macOS, Linux, and Windows.
pub fn run_ios_daemon(udid: &str, state_dir: &Path) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| PhontrolError::new("runtime_error", format!("tokio runtime failed: {e}")))?;

    rt.block_on(async move {
        let mut session = CoreDeviceSession::connect(udid).await?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            PhontrolError::new("io_error", format!("Failed binding iOS daemon port: {e}"))
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| PhontrolError::new("io_error", format!("local_addr failed: {e}")))?
            .port();
        let token = generate_bearer_token();
        let rec_path = daemon_record_path(state_dir, udid);
        let rec = IosDaemonRecord {
            pid: std::process::id(),
            port,
            token: token.clone(),
            udid: udid.to_string(),
            started_at: unix_secs_f64(),
        };
        atomic_write_json_private(&rec_path, &rec)?;

        let mut last_activity = Instant::now();
        let mut should_exit = false;

        while !should_exit {
            let accept_res = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
            let (stream, _peer) = match accept_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(_)) => continue,
                Err(_) => {
                    session.maybe_stop_idle_stream().await;
                    if last_activity.elapsed() >= Duration::from_secs(DAEMON_IDLE_EXIT_SECS) {
                        break;
                    }
                    continue;
                }
            };
            last_activity = Instant::now();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = TokioBufReader::new(read_half);
            let mut line = String::new();
            let read_ok = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                .await
                .is_ok_and(|r| r.is_ok());
            if !read_ok || line.len() > MAX_RPC_LINE_BYTES {
                continue;
            }
            let resp = match serde_json::from_str::<Value>(line.trim()) {
                Ok(req) => {
                    let req_tok = req["token"].as_str().unwrap_or("");
                    if req_tok != token {
                        json!({ "ok": false, "code": "unauthorized", "message": "Invalid daemon bearer token." })
                    } else {
                        let method = req["method"].as_str().unwrap_or("");
                        let params = &req["params"];
                        if method == "shutdown" {
                            should_exit = true;
                            json!({ "ok": true, "data": { "shutting_down": true } })
                        } else {
                            handle_daemon_method(&mut session, method, params).await
                        }
                    }
                }
                Err(e) => {
                    json!({ "ok": false, "code": "bad_request", "message": format!("Invalid JSON: {e}") })
                }
            };
            if let Ok(mut wire) = serde_json::to_vec(&resp) {
                wire.push(b'\n');
                let _ = write_half.write_all(&wire).await;
                let _ = write_half.flush().await;
            }
        }

        session.shutdown().await;
        let _ = fs::remove_file(&rec_path);
        Ok(())
    })
}

async fn handle_daemon_method(
    session: &mut CoreDeviceSession,
    method: &str,
    params: &Value,
) -> Value {
    let res: Result<Value> = match method {
        "ping" => Ok(json!({
            "udid": session.udid,
            "os_version": session.os_version,
            "model": session.model,
            "name": session.name,
        })),
        "screenshot" => session.screenshot_png().await.map(|png| {
            json!({
                "png_b64": base64::engine::general_purpose::STANDARD.encode(&png),
            })
        }),
        "observe" => session.observe().await.map(|(els, bundle, w, h, src)| {
            json!({
                "elements": els,
                "app_pkg": bundle,
                "width": w,
                "height": h,
                "source": src,
            })
        }),
        "tap" => {
            let x = params["x"].as_i64().unwrap_or(0) as i32;
            let y = params["y"].as_i64().unwrap_or(0) as i32;
            session
                .tap_pixels(x, y)
                .await
                .map(|_| json!({ "tapped": [x, y] }))
        }
        "long_press" => {
            let x = params["x"].as_i64().unwrap_or(0) as i32;
            let y = params["y"].as_i64().unwrap_or(0) as i32;
            let ms = params["duration_ms"].as_u64().unwrap_or(1000) as u32;
            session
                .long_press_pixels(x, y, ms)
                .await
                .map(|_| json!({ "held": [x, y], "duration_ms": ms }))
        }
        "swipe" => {
            let x1 = params["x1"].as_i64().unwrap_or(0) as i32;
            let y1 = params["y1"].as_i64().unwrap_or(0) as i32;
            let x2 = params["x2"].as_i64().unwrap_or(0) as i32;
            let y2 = params["y2"].as_i64().unwrap_or(0) as i32;
            let ms = params["duration_ms"].as_u64().unwrap_or(300) as u32;
            session
                .swipe_pixels(x1, y1, x2, y2, ms)
                .await
                .map(|_| json!({ "swiped": [x1, y1, x2, y2], "duration_ms": ms }))
        }
        "key" => {
            let name = params["name"].as_str().unwrap_or("");
            session.key(name).await.map(|_| json!({ "key": name }))
        }
        "type_text" => {
            let text = params["text"].as_str().unwrap_or("");
            let clear = params["clear"].as_bool().unwrap_or(false);
            let enter = params["enter"].as_bool().unwrap_or(false);
            session
                .type_text(text, clear, enter)
                .await
                .map(|method_used| json!({ "typed": text.chars().count(), "method": method_used }))
        }
        "clipboard_get" => session.clipboard_get().await.map(|t| json!({ "text": t })),
        "clipboard_set" => {
            let text = params["text"].as_str().unwrap_or("");
            session
                .clipboard_set(text)
                .await
                .map(|_| json!({ "set": true }))
        }
        "app_list" => {
            let user_only = params["user_only"].as_bool().unwrap_or(false);
            session
                .app_list(user_only)
                .await
                .map(|apps| json!({ "apps": apps }))
        }
        "app_launch" => {
            let bundle_id = params["bundle_id"].as_str().unwrap_or("");
            session.app_launch(bundle_id).await
        }
        "app_stop" => {
            let bundle_id = params["bundle_id"].as_str().unwrap_or("");
            session.app_stop(bundle_id).await
        }
        "open_uri" => {
            let uri = params["uri"].as_str().unwrap_or("");
            let bundle_id = params["bundle_id"].as_str();
            session.open_uri(uri, bundle_id).await
        }
        "battery" => session.battery().await,
        "net_status" => session.net_status().await,
        other => Err(PhontrolError::validation(
            "unknown_daemon_method",
            format!("Unknown iOS daemon method: {other:?}"),
        )),
    };

    match res {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(e) => json!({ "ok": false, "code": e.code, "message": e.message }),
    }
}

/// Synchronous client used by CLI commands to talk to the warm iOS daemon
/// (auto-spawning it on demand and cleaning up stale records).
pub struct IosDaemonClient;

impl IosDaemonClient {
    fn read_record(state_dir: &Path, udid: &str) -> Option<IosDaemonRecord> {
        let p = daemon_record_path(state_dir, udid);
        let raw = fs::read_to_string(p).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn call_existing(
        rec: &IosDaemonRecord,
        method: &str,
        params: &Value,
        timeout_sec: f64,
    ) -> Result<Value> {
        let addr: SocketAddr = format!("127.0.0.1:{}", rec.port).parse().unwrap();
        let dur = Duration::from_secs_f64(timeout_sec.clamp(1.0, 60.0));
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| {
                PhontrolError::device(
                    "ios_daemon_unreachable",
                    format!("iOS daemon connect failed: {e}"),
                )
            })?;
        let _ = stream.set_read_timeout(Some(dur));
        let _ = stream.set_write_timeout(Some(dur));

        let payload = json!({
            "token": rec.token,
            "method": method,
            "params": params,
        });
        let mut wire = serde_json::to_vec(&payload).unwrap();
        wire.push(b'\n');
        stream
            .write_all(&wire)
            .map_err(|e| PhontrolError::device("ios_daemon_error", format!("Write failed: {e}")))?;
        let _ = stream.flush();

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| PhontrolError::device("ios_daemon_error", format!("Read failed: {e}")))?;
        let parsed: Value = serde_json::from_str(line.trim()).map_err(|e| {
            PhontrolError::device("ios_daemon_error", format!("Invalid daemon JSON: {e}"))
        })?;
        if parsed["ok"].as_bool() == Some(true) {
            Ok(parsed["data"].clone())
        } else {
            let code = parsed["code"].as_str().unwrap_or("ios_error");
            let msg = parsed["message"]
                .as_str()
                .unwrap_or("iOS daemon request failed");
            Err(PhontrolError::device(code, msg))
        }
    }

    pub fn ensure_and_call(
        udid: &str,
        state_dir: &Path,
        method: &str,
        params: &Value,
        timeout_sec: f64,
    ) -> Result<Value> {
        if let Some(rec) = Self::read_record(state_dir, udid) {
            match Self::call_existing(&rec, method, params, timeout_sec) {
                Ok(data) => return Ok(data),
                Err(e) if e.code != "ios_daemon_unreachable" => return Err(e),
                Err(_) => {
                    let _ = fs::remove_file(daemon_record_path(state_dir, udid));
                }
            }
        }

        // Spawn warm in-binary daemon (`phontrol __ios-daemon`) detached from stdio.
        let exe = std::env::current_exe().map_err(|e| {
            PhontrolError::new("io_error", format!("Failed locating phontrol binary: {e}"))
        })?;
        let mut cmd = Command::new(&exe);
        cmd.arg("--state-dir")
            .arg(state_dir)
            .arg("__ios-daemon")
            .arg("--udid")
            .arg(udid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().map_err(|e| {
            PhontrolError::device(
                "ios_daemon_spawn_failed",
                format!("Failed spawning iOS daemon: {e}"),
            )
        })?;

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(rec) = Self::read_record(state_dir, udid)
                && Self::call_existing(&rec, "ping", &json!({}), 2.0).is_ok()
            {
                return Self::call_existing(&rec, method, params, timeout_sec);
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        Err(PhontrolError::device(
            "ios_daemon_timeout",
            format!(
                "Timed out starting warm iOS daemon for {udid}. Ensure the iPhone is unlocked, trusted, and Developer Mode is enabled."
            ),
        ))
    }
}
