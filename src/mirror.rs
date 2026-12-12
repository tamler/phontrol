use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::adb::{AdbClient, ResolvedDevice};
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::media::capture_pil_image;
use crate::state::DeviceStateStore;
use crate::vision::draw_grid_overlay;

const MAX_CONCURRENT_CONNS: usize = 16;
const MAX_STREAM_CLIENTS: usize = 4;
const MAX_HEADER_BYTES: usize = 8192;
const MAX_HEADERS_COUNT: usize = 32;
const MAX_BODY_BYTES: usize = 4096;
const FRAME_STALE_SECS: f64 = 5.0;

const MIRROR_HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>phontrol mirror</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    background: radial-gradient(circle at 20% 10%, #111c33 0%, #070b14 65%);
    color: #e2e8f0;
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", sans-serif;
    min-height: 100vh;
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 18px;
    gap: 14px;
  }
  .bar {
    width: 100%;
    max-width: 960px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    background: rgba(15, 23, 42, 0.82);
    border: 1px solid #1e293b;
    border-radius: 12px;
    padding: 10px 16px;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 13px;
  }
  .brand { font-weight: 800; color: #f8fafc; font-size: 15px; display: flex; align-items: center; gap: 8px; }
  .dot { width: 9px; height: 9px; border-radius: 50%; background: #34d399; box-shadow: 0 0 10px #34d399; }
  .dot.stale { background: #f59e0b; box-shadow: 0 0 10px #f59e0b; }
  .meta { color: #94a3b8; }
  .controls { display: flex; gap: 14px; align-items: center; }
  label { display: flex; align-items: center; gap: 6px; cursor: pointer; color: #cbd5e1; }
  .stage {
    position: relative;
    border-radius: 22px;
    padding: 10px;
    background: #0b1120;
    border: 2px solid #24324a;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.65);
  }
  .viewport {
    position: relative;
    display: inline-block;
    border-radius: 14px;
    overflow: hidden;
    line-height: 0;
  }
  #stream {
    display: block;
    max-height: calc(100vh - 130px);
    max-width: calc(100vw - 60px);
    user-select: none;
    -webkit-user-drag: none;
  }
  #overlay {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
  }
  .interactive #stream { cursor: crosshair; }
  @keyframes ripple {
    0% { r: 8; opacity: 0.95; stroke-width: 4; }
    100% { r: 44; opacity: 0; stroke-width: 1; }
  }
  .tap-ripple { fill: rgba(52, 211, 153, 0.25); stroke: #34d399; animation: ripple 0.9s ease-out forwards; }
</style>
</head>
<body>
  <div class="bar">
    <div class="brand"><span id="dot" class="dot"></span>phontrol mirror <span id="mode" class="meta"></span></div>
    <div id="info" class="meta">connecting...</div>
    <div class="controls">
      <label><input id="chkRefs" type="checkbox" checked /> [ref] overlay</label>
      <span id="coords" class="meta">@--,--</span>
    </div>
  </div>
  <div class="stage">
    <div id="viewport" class="viewport">
      <img id="stream" src="/stream" alt="Android live stream" />
      <svg id="overlay"></svg>
    </div>
  </div>
<script>
const CONTROL_TOKEN = "__PHONTROL_TOKEN__";
const img = document.getElementById('stream');
const svg = document.getElementById('overlay');
const vp = document.getElementById('viewport');
const dot = document.getElementById('dot');
const info = document.getElementById('info');
const modeEl = document.getElementById('mode');
const coordsEl = document.getElementById('coords');
const chkRefs = document.getElementById('chkRefs');
let devW = 720, devH = 1560, interactive = false, isStale = true, lastEventTs = 0;

function esc(s) { return String(s).replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c])); }

async function pollState() {
  try {
    const res = await fetch('/state.json', { cache: 'no-store' });
    if (!res.ok) return;
    const st = await res.json();
    if (st.device_width > 0) devW = st.device_width;
    if (st.device_height > 0) devH = st.device_height;
    interactive = Boolean(st.interactive);
    isStale = Boolean(st.stale);
    vp.classList.toggle('interactive', interactive && !isStale);
    dot.classList.toggle('stale', isStale);
    modeEl.textContent = interactive ? (isStale ? '(stale)' : '(interactive)') : '(read-only)';
    info.textContent = `${st.serial} · ${devW}x${devH} · ${st.app_pkg || 'idle'} · ${st.fps.toFixed(1)} fps${isStale ? ' · STALE' : ''}`;
    svg.setAttribute('viewBox', `0 0 ${devW} ${devH}`);

    let html = '';
    if (chkRefs.checked && Array.isArray(st.refs)) {
      for (const r of st.refs) {
        const b = r.bounds;
        if (!b || b.w <= 0 || b.h <= 0) continue;
        html += `<rect x="${b.x}" y="${b.y}" width="${b.w}" height="${b.h}" fill="rgba(16,185,129,0.08)" stroke="#34d399" stroke-width="2" rx="4"/>`;
        const tag = esc(r.ref);
        const tw = Math.max(30, tag.length * 8 + 10);
        const ty = Math.max(0, b.y - 20);
        html += `<rect x="${b.x}" y="${ty}" width="${tw}" height="19" fill="#064e3b" stroke="#34d399" stroke-width="1" rx="3"/>`;
        html += `<text x="${b.x + 5}" y="${ty + 14}" fill="#ecfdf5" font-family="monospace" font-size="13" font-weight="700">${tag}</text>`;
      }
    }
    if (Array.isArray(st.events)) {
      const now = Date.now() / 1000;
      for (const ev of st.events) {
        if (now - ev.ts <= 3.0) {
          html += `<circle class="tap-ripple" cx="${ev.x}" cy="${ev.y}" r="14"/>`;
          if (ev.label) {
            html += `<text x="${ev.x + 16}" y="${ev.y - 8}" fill="#6ee7b7" font-family="monospace" font-size="16" font-weight="700">${esc(ev.kind)} ${esc(ev.label)}</text>`;
          }
        }
        if (ev.ts > lastEventTs) lastEventTs = ev.ts;
      }
    }
    svg.innerHTML = html;
  } catch (_) {}
}

img.addEventListener('mousemove', (e) => {
  const rect = img.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return;
  const x = Math.min(devW - 1, Math.max(0, Math.floor((e.clientX - rect.left) / rect.width * devW)));
  const y = Math.min(devH - 1, Math.max(0, Math.floor((e.clientY - rect.top) / rect.height * devH)));
  coordsEl.textContent = `@${x},${y}`;
});

img.addEventListener('click', async (e) => {
  if (!interactive || isStale || !CONTROL_TOKEN) return;
  const rect = img.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return;
  const x = Math.min(devW - 1, Math.max(0, Math.floor((e.clientX - rect.left) / rect.width * devW)));
  const y = Math.min(devH - 1, Math.max(0, Math.floor((e.clientY - rect.top) / rect.height * devH)));
  await fetch('/tap', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Phontrol-Token': CONTROL_TOKEN,
    },
    body: JSON.stringify({ x, y })
  });
});

setInterval(pollState, 350);
pollState();
</script>
</body>
</html>
"##;

#[derive(Default)]
struct SharedMirrorState {
    jpeg: Vec<u8>,
    seq: u64,
    device_width: u32,
    device_height: u32,
    app_pkg: String,
    fps: f64,
    last_frame_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct MirrorConfig {
    pub bind: String,
    pub port: u16,
    pub fps: u32,
    pub max_dim: u32,
    pub quality: u8,
    pub grid: bool,
    pub grid_step: u32,
    pub interactive: bool,
    pub allow_remote: bool,
    pub duration_sec: Option<f64>,
}

fn generate_control_token() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        filled = true;
    }
    if !filled {
        let mut h = Sha256::new();
        let rs = RandomState::new();
        let mut hasher = rs.build_hasher();
        hasher.write_u32(std::process::id());
        h.update(hasher.finish().to_le_bytes());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h.update(nanos.to_le_bytes());
        let digest = h.finalize();
        bytes.copy_from_slice(&digest[..16]);
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn is_loopback_bind(bind: &str) -> bool {
    let b = bind.trim().trim_matches(|c| c == '[' || c == ']');
    if b.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = b.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    if let Ok(mut addrs) = (b, 0u16).to_socket_addrs() {
        let mut any = false;
        for a in &mut addrs {
            any = true;
            if !a.ip().is_loopback() {
                return false;
            }
        }
        return any;
    }
    false
}

/// Strictly validate an HTTP `Origin` value for loopback hosts (no subdomain spoofing).
pub fn is_loopback_origin(val: &str) -> bool {
    let v = val.trim().to_ascii_lowercase();
    let Some(rest) = v.strip_prefix("http://") else {
        return false;
    };
    if let Some(after) = rest.strip_prefix("[::1]") {
        return after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    for host in ["127.0.0.1", "localhost"] {
        if let Some(after) = rest.strip_prefix(host) {
            return after.is_empty()
                || after
                    .strip_prefix(':')
                    .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        }
    }
    false
}

fn is_allowed_host(host_hdr: &str, bind: &str, actual_port: u16, loopback_only: bool) -> bool {
    let h = host_hdr.trim().to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    if loopback_only {
        h == format!("127.0.0.1:{actual_port}")
            || h == format!("localhost:{actual_port}")
            || h == format!("[::1]:{actual_port}")
            || (actual_port == 80 && matches!(h.as_str(), "127.0.0.1" | "localhost" | "[::1]"))
    } else {
        let b = bind.trim().to_ascii_lowercase();
        let b_norm = if b.contains(':') && !b.starts_with('[') {
            format!("[{b}]")
        } else {
            b
        };
        h == format!("{b_norm}:{actual_port}")
            || h == format!("127.0.0.1:{actual_port}")
            || h == format!("localhost:{actual_port}")
    }
}

fn is_allowed_origin(origin_hdr: &str, bind: &str, actual_port: u16, loopback_only: bool) -> bool {
    let Some(rest) = origin_hdr
        .trim()
        .to_ascii_lowercase()
        .strip_prefix("http://")
        .map(ToString::to_string)
    else {
        return false;
    };
    is_allowed_host(&rest, bind, actual_port, loopback_only)
}

fn encode_jpeg(img: &image::DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| PhontrolError::new("encode_error", format!("JPEG encode failed: {e}")))?;
    Ok(out)
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(body);
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    host: String,
    origin: String,
    content_type: String,
    token: String,
    body: Vec<u8>,
}

enum HttpParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
    Timeout,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_len: usize,
    total_read: &mut usize,
    deadline: Instant,
) -> std::result::Result<Option<String>, HttpParseError> {
    let mut buf = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Err(HttpParseError::Timeout);
        }
        let available = match reader.fill_buf() {
            Ok([]) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                return Err(HttpParseError::BadRequest("truncated header line"));
            }
            Ok(b) => b,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(HttpParseError::Timeout);
            }
            Err(_) => return Err(HttpParseError::BadRequest("socket read error")),
        };
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = pos + 1;
            if *total_read + take_len > MAX_HEADER_BYTES || buf.len() + take_len > max_len {
                return Err(HttpParseError::PayloadTooLarge);
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            *total_read += take_len;
            let s = String::from_utf8(buf)
                .map_err(|_| HttpParseError::BadRequest("non-utf8 header"))?;
            return Ok(Some(s));
        }
        let avail_len = available.len();
        if *total_read + avail_len > MAX_HEADER_BYTES || buf.len() + avail_len > max_len {
            return Err(HttpParseError::PayloadTooLarge);
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
        *total_read += avail_len;
    }
}

fn parse_http_request(
    stream: &TcpStream,
) -> std::result::Result<ParsedHttpRequest, HttpParseError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream);
    let mut total_hdr_bytes = 0usize;

    let Some(req_line) = read_bounded_line(&mut reader, 2048, &mut total_hdr_bytes, deadline)?
    else {
        return Err(HttpParseError::BadRequest("empty request"));
    };
    let parts: Vec<&str> = req_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace()
        .collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        return Err(HttpParseError::BadRequest("invalid request line"));
    }
    let method = parts[0].to_string();
    let path = parts[1].split('?').next().unwrap_or(parts[1]).to_string();

    let mut host = String::new();
    let mut origin = String::new();
    let mut content_type = String::new();
    let mut token = String::new();
    let mut content_len: Option<usize> = None;
    let mut header_count = 0usize;
    let mut saw_end = false;

    while let Some(hdr) = read_bounded_line(&mut reader, 2048, &mut total_hdr_bytes, deadline)? {
        if hdr == "\r\n" || hdr == "\n" {
            saw_end = true;
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADERS_COUNT {
            return Err(HttpParseError::BadRequest("too many headers"));
        }
        let Some((k, v)) = hdr.split_once(':') else {
            return Err(HttpParseError::BadRequest("malformed header"));
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("host") {
            if !host.is_empty() {
                return Err(HttpParseError::BadRequest("duplicate host header"));
            }
            host = val.to_string();
        } else if key.eq_ignore_ascii_case("origin") {
            origin = val.to_string();
        } else if key.eq_ignore_ascii_case("content-type") {
            content_type = val.to_string();
        } else if key.eq_ignore_ascii_case("x-phontrol-token") {
            token = val.to_string();
        } else if key.eq_ignore_ascii_case("content-length") {
            if content_len.is_some() {
                return Err(HttpParseError::BadRequest("duplicate content-length"));
            }
            let n: usize = val
                .parse()
                .map_err(|_| HttpParseError::BadRequest("invalid content-length"))?;
            if n > MAX_BODY_BYTES {
                return Err(HttpParseError::PayloadTooLarge);
            }
            content_len = Some(n);
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(HttpParseError::BadRequest("transfer-encoding unsupported"));
        }
    }

    if !saw_end {
        return Err(HttpParseError::BadRequest("incomplete headers"));
    }

    let mut body = Vec::new();
    if let Some(n) = content_len
        && n > 0
    {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(HttpParseError::Timeout);
        }
        let _ = stream.set_read_timeout(Some(rem));
        body.resize(n, 0);
        reader.read_exact(&mut body).map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                HttpParseError::Timeout
            } else {
                HttpParseError::BadRequest("truncated body")
            }
        })?;
    }

    Ok(ParsedHttpRequest {
        method,
        path,
        host,
        origin,
        content_type,
        token,
        body,
    })
}

struct MirrorContext<A: AdbClient> {
    shared: Arc<RwLock<SharedMirrorState>>,
    stop: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    active_streams: Arc<AtomicUsize>,
    adb: A,
    serial: String,
    store: DeviceStateStore,
    bind: String,
    actual_port: u16,
    loopback_only: bool,
    interactive: bool,
    control_token: String,
}

struct AtomicDecrement(Arc<AtomicUsize>);
impl Drop for AtomicDecrement {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn handle_client<A: AdbClient>(mut stream: TcpStream, ctx: Arc<MirrorContext<A>>) {
    let _conn_guard = AtomicDecrement(ctx.active_conns.clone());
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let req = match parse_http_request(&stream) {
        Ok(r) => r,
        Err(HttpParseError::PayloadTooLarge) => {
            write_http_response(
                &mut stream,
                "413 Payload Too Large",
                "application/json",
                "",
                br#"{"ok":false,"error":"payload too large"}"#,
            );
            return;
        }
        Err(HttpParseError::Timeout) => {
            write_http_response(
                &mut stream,
                "408 Request Timeout",
                "application/json",
                "",
                br#"{"ok":false,"error":"request timeout"}"#,
            );
            return;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            let body = json!({ "ok": false, "error": msg }).to_string();
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "application/json",
                "",
                body.as_bytes(),
            );
            return;
        }
    };

    // Strict Host authority check on EVERY route (blocks DNS rebinding attacks).
    if !is_allowed_host(&req.host, &ctx.bind, ctx.actual_port, ctx.loopback_only) {
        write_http_response(
            &mut stream,
            "403 Forbidden",
            "application/json",
            "",
            br#"{"ok":false,"error":"forbidden host"}"#,
        );
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            let injected_token = if ctx.interactive {
                ctx.control_token.as_str()
            } else {
                ""
            };
            let html = MIRROR_HTML_TEMPLATE.replace("__PHONTROL_TOKEN__", injected_token);
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                "Content-Security-Policy: frame-ancestors 'none'\r\nX-Frame-Options: DENY\r\n",
                html.as_bytes(),
            );
        }
        ("GET", "/frame.jpg") => {
            let jpeg = ctx
                .shared
                .read()
                .ok()
                .map(|s| s.jpeg.clone())
                .unwrap_or_default();
            if jpeg.is_empty() {
                write_http_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "text/plain",
                    "",
                    b"waiting for first frame",
                );
                return;
            }
            write_http_response(&mut stream, "200 OK", "image/jpeg", "", &jpeg);
        }
        ("GET", "/state.json") => {
            let (dw, dh, app, fps, frame_age_ms, stale) = ctx
                .shared
                .read()
                .ok()
                .map(|s| {
                    let age = s.last_frame_at.map(|t| t.elapsed().as_secs_f64());
                    let stale = age.is_none_or(|a| a > FRAME_STALE_SECS);
                    (
                        s.device_width,
                        s.device_height,
                        s.app_pkg.clone(),
                        s.fps,
                        age.map(|a| (a * 1000.0).round() as u64),
                        stale,
                    )
                })
                .unwrap_or((0, 0, String::new(), 0.0, None, true));

            // Strictly non-mutating read of refs.json, filtered to latest generation + current app.
            let refs: Vec<Value> = ctx
                .store
                .peek_refs_readonly()
                .map(|st| {
                    let mut items: Vec<(String, &crate::state::RefDetail)> = st
                        .ref_details
                        .iter()
                        .filter(|(_, d)| {
                            d.epoch == st.epoch
                                && d.generation == st.generation
                                && (app.is_empty() || d.app_pkg.is_empty() || d.app_pkg == app)
                        })
                        .map(|(k, d)| (k.clone(), d))
                        .collect();
                    items.sort_by(|a, b| a.0.cmp(&b.0));
                    items
                        .into_iter()
                        .take(80)
                        .map(|(k, d)| {
                            json!({
                                "ref": k,
                                "role": d.role,
                                "label": d.label,
                                "bounds": { "x": d.bounds.x, "y": d.bounds.y, "w": d.bounds.w, "h": d.bounds.h },
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let events = ctx.store.load_ui_events();
            let payload = json!({
                "serial": ctx.serial,
                "device_width": dw,
                "device_height": dh,
                "app_pkg": app,
                "fps": fps,
                "frame_age_ms": frame_age_ms,
                "stale": stale,
                "interactive": ctx.interactive,
                "refs": refs,
                "events": events,
            })
            .to_string();
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json",
                "",
                payload.as_bytes(),
            );
        }
        ("GET", "/stream") => {
            let prev = ctx.active_streams.fetch_add(1, Ordering::AcqRel);
            if prev >= MAX_STREAM_CLIENTS {
                ctx.active_streams.fetch_sub(1, Ordering::AcqRel);
                write_http_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "text/plain",
                    "",
                    b"too many concurrent stream clients",
                );
                return;
            }
            let _stream_guard = AtomicDecrement(ctx.active_streams.clone());
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
            if stream.write_all(hdr.as_bytes()).is_err() {
                return;
            }
            let mut last_seq = 0u64;
            while !ctx.stop.load(Ordering::Relaxed) {
                let maybe = ctx.shared.read().ok().and_then(|s| {
                    if s.seq != last_seq && !s.jpeg.is_empty() {
                        Some((s.seq, s.jpeg.clone()))
                    } else {
                        None
                    }
                });
                if let Some((seq, jpeg)) = maybe {
                    last_seq = seq;
                    let part_hdr = format!(
                        "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                        jpeg.len()
                    );
                    if stream.write_all(part_hdr.as_bytes()).is_err()
                        || stream.write_all(&jpeg).is_err()
                        || stream.write_all(b"\r\n").is_err()
                        || stream.flush().is_err()
                    {
                        break;
                    }
                } else {
                    thread::sleep(Duration::from_millis(40));
                }
            }
        }
        ("POST", "/tap") => {
            if !ctx.interactive {
                write_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"mirror is read-only"}"#,
                );
                return;
            }
            if req.token != ctx.control_token {
                write_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"invalid control token"}"#,
                );
                return;
            }
            if !req
                .content_type
                .to_ascii_lowercase()
                .starts_with("application/json")
            {
                write_http_response(
                    &mut stream,
                    "415 Unsupported Media Type",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"content-type must be application/json"}"#,
                );
                return;
            }
            if !req.origin.is_empty()
                && !is_allowed_origin(&req.origin, &ctx.bind, ctx.actual_port, ctx.loopback_only)
            {
                write_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"origin forbidden"}"#,
                );
                return;
            }
            let (dw, dh, stale) = ctx
                .shared
                .read()
                .ok()
                .map(|s| {
                    let stale = s
                        .last_frame_at
                        .is_none_or(|t| t.elapsed().as_secs_f64() > FRAME_STALE_SECS);
                    (s.device_width, s.device_height, stale)
                })
                .unwrap_or((0, 0, true));
            if stale || dw == 0 || dh == 0 {
                write_http_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"frame stale or unavailable"}"#,
                );
                return;
            }
            let Ok(v) = serde_json::from_slice::<Value>(&req.body) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"invalid json body"}"#,
                );
                return;
            };
            let (Some(x), Some(y)) = (v["x"].as_i64(), v["y"].as_i64()) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"invalid coords"}"#,
                );
                return;
            };
            if x < 0 || y < 0 || x >= dw as i64 || y >= dh as i64 {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"coords out of device bounds"}"#,
                );
                return;
            }
            let Ok(_lock) = ctx.store.lock(5.0) else {
                write_http_response(
                    &mut stream,
                    "409 Conflict",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"device lock busy"}"#,
                );
                return;
            };
            let (xs, ys) = (x.to_string(), y.to_string());
            match ctx
                .adb
                .shell_args(&ctx.serial, &["input", "tap", &xs, &ys], 5.0, true)
            {
                Ok(_) => {
                    ctx.store
                        .record_ui_event("tap", x as i32, y as i32, Some("mirror"));
                    write_http_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        br#"{"ok":true}"#,
                    );
                }
                Err(e) => {
                    let body = json!({ "ok": false, "error": e.message }).to_string();
                    write_http_response(
                        &mut stream,
                        "502 Bad Gateway",
                        "application/json",
                        "",
                        body.as_bytes(),
                    );
                }
            }
        }
        _ => {
            write_http_response(&mut stream, "404 Not Found", "text/plain", "", b"not found");
        }
    }
}

pub fn run_mirror_server<A: AdbClient + Clone + Send + Sync + 'static>(
    adb: A,
    dev: ResolvedDevice,
    store: DeviceStateStore,
    cfg: MirrorConfig,
) -> Result<Value> {
    if !(1..=15).contains(&cfg.fps) {
        return Err(PhontrolError::validation(
            "invalid_fps",
            "--fps must be between 1 and 15.",
        ));
    }
    if !(1..=95).contains(&cfg.quality) {
        return Err(PhontrolError::validation(
            "invalid_quality",
            "--quality must be between 1 and 95.",
        ));
    }
    if cfg.grid && !(20..=2000).contains(&cfg.grid_step) {
        return Err(PhontrolError::validation(
            "invalid_grid_step",
            "--grid-step must be between 20 and 2000.",
        ));
    }
    if let Some(dur) = cfg.duration_sec
        && (!dur.is_finite() || dur <= 0.0 || dur > 86_400.0)
    {
        return Err(PhontrolError::validation(
            "invalid_duration",
            "--duration must be a finite number in (0, 86400].",
        ));
    }
    let loopback_only = is_loopback_bind(&cfg.bind);
    if !loopback_only && !cfg.allow_remote {
        return Err(PhontrolError::validation(
            "remote_bind_disallowed",
            format!(
                "Refusing to bind mirror to non-loopback address {:?} without --allow-remote (mirror serves unencrypted HTTP; prefer 127.0.0.1 or SSH/Tailscale tunnel).",
                cfg.bind
            ),
        ));
    }

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let listener = TcpListener::bind(&addr).map_err(|e| {
        PhontrolError::new(
            "bind_failed",
            format!("Failed to bind mirror server on {addr}: {e}"),
        )
    })?;
    run_mirror_on_listener(adb, dev, store, cfg, listener, None)
}

/// Serve the mirror on an already-bound `TcpListener` (ideal for zero-race tests).
pub fn run_mirror_on_listener<A: AdbClient + Clone + Send + Sync + 'static>(
    adb: A,
    dev: ResolvedDevice,
    store: DeviceStateStore,
    cfg: MirrorConfig,
    listener: TcpListener,
    ready_tx: Option<std::sync::mpsc::Sender<(u16, String)>>,
) -> Result<Value> {
    let loopback_only = is_loopback_bind(&cfg.bind);
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);
    let _ = listener.set_nonblocking(true);
    let control_token = generate_control_token();

    struct MirrorActiveGuard(DeviceStateStore);
    impl Drop for MirrorActiveGuard {
        fn drop(&mut self) {
            self.0.set_mirror_active(false);
        }
    }
    store.set_mirror_active(true);
    let _active_guard = MirrorActiveGuard(store.clone());

    let url = format!("http://{}:{actual_port}", cfg.bind);
    eprintln!(
        "phontrol mirror listening on {url} (device={}, mode={})",
        dev.serial,
        if cfg.interactive {
            "interactive"
        } else {
            "read-only"
        }
    );

    if let Some(tx) = ready_tx {
        let _ = tx.send((actual_port, control_token.clone()));
    }

    let shared = Arc::new(RwLock::new(SharedMirrorState::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let active_conns = Arc::new(AtomicUsize::new(0));
    let active_streams = Arc::new(AtomicUsize::new(0));

    let ctx = Arc::new(MirrorContext {
        shared: shared.clone(),
        stop: stop.clone(),
        active_conns: active_conns.clone(),
        active_streams,
        adb: adb.clone(),
        serial: dev.serial.clone(),
        store: store.clone(),
        bind: cfg.bind.clone(),
        actual_port,
        loopback_only,
        interactive: cfg.interactive,
        control_token,
    });

    // Background capture thread so multiple browser tabs share one ADB capture loop.
    let cap_shared = shared.clone();
    let cap_stop = stop.clone();
    let cap_adb = adb;
    let cap_serial = dev.serial.clone();
    let cap_store = store;
    let cap_cfg = cfg.clone();
    let cap_handle = thread::spawn(move || {
        let interval = Duration::from_secs_f64(1.0 / cap_cfg.fps as f64);
        let mut seq = 0u64;
        let mut last_meta_at = Instant::now() - Duration::from_secs(10);
        let mut last_marker_at = Instant::now();
        let mut cached_app = String::new();
        while !cap_stop.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            if last_marker_at.elapsed() >= Duration::from_secs(30) {
                cap_store.set_mirror_active(true);
                last_marker_at = Instant::now();
            }
            if last_meta_at.elapsed() >= Duration::from_secs(1) {
                if let Ok(m) = cap_adb.screen_meta(&cap_serial, 4.0) {
                    cached_app = m.app_pkg;
                }
                last_meta_at = Instant::now();
            }
            if let Ok((img, _)) = capture_pil_image(&cap_adb, &cap_serial, 6.0) {
                let (dw, dh) = (img.width(), img.height());
                let (scale, mut out_img) = if cap_cfg.max_dim > 0 && dw.max(dh) > cap_cfg.max_dim {
                    let sc = cap_cfg.max_dim as f64 / dw.max(dh) as f64;
                    let nw = ((dw as f64 * sc).round() as u32).max(1);
                    let nh = ((dh as f64 * sc).round() as u32).max(1);
                    (sc, img.resize_exact(nw, nh, FilterType::Triangle))
                } else {
                    (1.0, img)
                };
                if cap_cfg.grid
                    && let Ok(g) = draw_grid_overlay(&out_img, cap_cfg.grid_step, scale, (0, 0))
                {
                    out_img = g;
                }
                if let Ok(jpeg) = encode_jpeg(&out_img, cap_cfg.quality) {
                    seq += 1;
                    let dt = t0.elapsed().as_secs_f64().max(0.001);
                    if let Ok(mut st) = cap_shared.write() {
                        st.jpeg = jpeg;
                        st.seq = seq;
                        st.device_width = dw;
                        st.device_height = dh;
                        st.app_pkg = cached_app.clone();
                        st.fps = (1.0 / dt).min(cap_cfg.fps as f64);
                        st.last_frame_at = Some(Instant::now());
                    }
                }
            }
            let elapsed = t0.elapsed();
            if elapsed < interval {
                thread::sleep(interval - elapsed);
            }
        }
    });

    let started = Instant::now();
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
    loop {
        if let Some(dur) = cfg.duration_sec
            && started.elapsed().as_secs_f64() >= dur
        {
            break;
        }
        // Reap finished worker handles periodically so memory stays bounded.
        workers.retain(|h| !h.is_finished());

        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let prev = active_conns.fetch_add(1, Ordering::AcqRel);
                if prev >= MAX_CONCURRENT_CONNS {
                    active_conns.fetch_sub(1, Ordering::AcqRel);
                    write_http_response(
                        &mut stream,
                        "503 Service Unavailable",
                        "application/json",
                        "",
                        br#"{"ok":false,"error":"too many concurrent connections"}"#,
                    );
                    continue;
                }
                let ctx_c = ctx.clone();
                workers.push(thread::spawn(move || handle_client(stream, ctx_c)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = cap_handle.join();
    // Wait for all active handlers to finish cleanly before returning.
    for h in workers {
        let _ = h.join();
    }
    let frames = shared.read().map(|s| s.seq).unwrap_or(0);
    Ok(json!({
        "url": url,
        "port": actual_port,
        "frames_captured": frames,
        "elapsed_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
    }))
}

#[allow(dead_code)]
fn _driver_type_marker(_: &PhoneDriver<'_>) {}
