use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::DynamicImage;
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

const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_STREAM_CLIENTS: usize = 12;
const MAX_HEADER_BYTES: usize = 8192;
const MAX_HEADERS_COUNT: usize = 32;
const MAX_BODY_BYTES: usize = 4096;
const FRAME_STALE_SECS: f64 = 5.0;
const STREAM_KEEPALIVE_SECS: f64 = 2.5;

const MIRROR_HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>phontrol mirror</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body { height: 100%; overflow: hidden; }
  body {
    background: radial-gradient(circle at 20% 10%, #111c33 0%, #070b14 65%);
    color: #e2e8f0;
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", sans-serif;
    height: 100vh;
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 10px 14px;
    gap: 10px;
  }
  .bar {
    flex: 0 0 auto;
    width: 100%;
    max-width: 960px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    background: rgba(15, 23, 42, 0.82);
    border: 1px solid #1e293b;
    border-radius: 12px;
    padding: 8px 14px;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 13px;
  }
  .brand { font-weight: 800; color: #f8fafc; font-size: 15px; display: flex; align-items: center; gap: 8px; }
  .dot { width: 9px; height: 9px; border-radius: 50%; background: #34d399; box-shadow: 0 0 10px #34d399; }
  .dot.stale { background: #f59e0b; box-shadow: 0 0 10px #f59e0b; }
  .meta { color: #94a3b8; }
  .controls { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
  .btn { background: #1e293b; color: #e2e8f0; border: 1px solid #334155; border-radius: 6px; padding: 3px 9px; font-family: inherit; font-size: 12px; cursor: pointer; }
  .btn:hover { background: #334155; }
  .btn.hidden, .hidden { display: none; }
  .type-form { display: inline-flex; align-items: center; gap: 6px; }
  .type-input { background: #0f172a; color: #f8fafc; border: 1px solid #334155; border-radius: 6px; padding: 3px 8px; font-family: inherit; font-size: 12px; width: 150px; outline: none; }
  .type-input:focus { border-color: #34d399; }
  label { display: flex; align-items: center; gap: 6px; cursor: pointer; color: #cbd5e1; }
  .stage {
    flex: 1 1 auto;
    min-height: 0;
    min-width: 0;
    max-width: 100%;
    display: flex;
    align-items: center;
    justify-content: center;
    position: relative;
    border-radius: 20px;
    padding: 8px;
    background: #0b1120;
    border: 2px solid #24324a;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.65);
  }
  .viewport {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
    height: 100%;
    max-width: 100%;
    border-radius: 12px;
    overflow: hidden;
    line-height: 0;
  }
  #stream {
    display: block;
    max-height: 100%;
    max-width: 100%;
    width: auto;
    height: auto;
    object-fit: contain;
    touch-action: none;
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
      <button id="btnBack" class="btn hidden" type="button">Back</button>
      <button id="btnHome" class="btn hidden" type="button">Home</button>
      <button id="btnRecents" class="btn hidden" type="button">Recents</button>
      <form id="typeForm" class="type-form hidden">
        <input id="typeInput" class="type-input" type="text" placeholder="Type to phone..." autocomplete="off" />
        <button class="btn" type="submit">Send</button>
      </form>
      <label><input id="chkRefs" type="checkbox" checked /> [ref] overlay</label>
      <span id="coords" class="meta">@--,--</span>
    </div>
  </div>
  <div class="stage">
    <div id="viewport" class="viewport">
      <img id="stream" src="/stream" alt="Phone live stream" />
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
const navBtns = [
  [document.getElementById('btnBack'), 'back'],
  [document.getElementById('btnHome'), 'home'],
  [document.getElementById('btnRecents'), 'recents'],
];
const typeForm = document.getElementById('typeForm');
const typeInput = document.getElementById('typeInput');
let devW = 720, devH = 1560, interactive = false, isStale = true, lastEventTs = 0;
let dragStart = null;
let wheelAccX = 0, wheelAccY = 0, wheelTimer = null, wheelBusy = false;
let shiftEnter = false;
let reconnectDelay = 300;
let reconnectTimer = null;

function reconnectStream() {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    img.src = '/stream?t=' + Date.now();
    reconnectDelay = Math.min(2000, Math.round(reconnectDelay * 1.5));
  }, reconnectDelay);
}

img.addEventListener('load', () => { reconnectDelay = 300; });
img.addEventListener('error', () => { reconnectStream(); });
document.addEventListener('visibilitychange', () => {
  if (!document.hidden && (!img.complete || img.naturalWidth === 0)) {
    reconnectDelay = 150;
    reconnectStream();
  }
});

function esc(s) { return String(s).replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c])); }

async function postControl(path, body) {
  if (!interactive || isStale || !CONTROL_TOKEN) return;
  await fetch(path, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Phontrol-Token': CONTROL_TOKEN,
    },
    body: JSON.stringify(body),
  });
}

for (const [btn, keyName] of navBtns) {
  btn.addEventListener('click', () => postControl('/key', { key: keyName }));
}
typeInput.addEventListener('keydown', (e) => {
  shiftEnter = e.key === 'Enter' && e.shiftKey;
});
typeForm.addEventListener('submit', async (e) => {
  e.preventDefault();
  const text = typeInput.value;
  if (!text) return;
  const enter = !shiftEnter;
  shiftEnter = false;
  typeInput.value = '';
  await postControl('/type', { text, enter });
});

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
    for (const [btn] of navBtns) btn.classList.toggle('hidden', !interactive);
    typeForm.classList.toggle('hidden', !interactive);
    modeEl.textContent = interactive ? (isStale ? '(stale)' : '(interactive)') : '(read-only)';
    const plat = st.platform ? `[${st.platform}] ` : '';
    const tx = st.transport ? ` · ${st.transport}` : '';
    const privTag = st.privacy_blank ? ` · PRIVACY${st.privacy_label ? ' (' + st.privacy_label + ')' : ''}` : '';
    info.textContent = `${plat}${st.serial} · ${devW}x${devH} · ${st.app_pkg || 'idle'} · ${st.fps.toFixed(1)} fps${tx}${privTag}${isStale ? ' · STALE' : ''}`;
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
    if (!isStale && st.seq > 0 && img.naturalWidth === 0) {
      reconnectStream();
    }
  } catch (_) {}
}

function eventCoords(e) {
  const rect = img.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const x = Math.min(devW - 1, Math.max(0, Math.floor((e.clientX - rect.left) / rect.width * devW)));
  const y = Math.min(devH - 1, Math.max(0, Math.floor((e.clientY - rect.top) / rect.height * devH)));
  return { x, y };
}

img.addEventListener('pointermove', (e) => {
  const c = eventCoords(e);
  if (c) coordsEl.textContent = `@${c.x},${c.y}`;
});

img.addEventListener('pointerdown', (e) => {
  if (!interactive || isStale || !CONTROL_TOKEN) return;
  const c = eventCoords(e);
  if (c) dragStart = { x: c.x, y: c.y, t: performance.now() };
});

img.addEventListener('pointerup', async (e) => {
  if (!interactive || isStale || !CONTROL_TOKEN) { dragStart = null; return; }
  const c = eventCoords(e);
  const start = dragStart;
  dragStart = null;
  if (!c) return;
  if (start && Math.hypot(c.x - start.x, c.y - start.y) >= 16) {
    const dur = Math.min(1500, Math.max(120, Math.round(performance.now() - start.t)));
    await postControl('/swipe', { x1: start.x, y1: start.y, x2: c.x, y2: c.y, duration_ms: dur });
  } else {
    await postControl('/tap', { x: c.x, y: c.y });
  }
});

img.addEventListener('wheel', (e) => {
  if (!interactive || isStale || !CONTROL_TOKEN) return;
  e.preventDefault();
  wheelAccX += e.deltaX;
  wheelAccY += e.deltaY;
  if (wheelTimer) return;
  wheelTimer = setTimeout(async () => {
    const dx = wheelAccX, dy = wheelAccY;
    wheelAccX = 0; wheelAccY = 0; wheelTimer = null;
    if (wheelBusy || (Math.abs(dx) < 8 && Math.abs(dy) < 8)) return;
    wheelBusy = true;
    try {
      const cx = Math.floor(devW / 2), cy = Math.floor(devH / 2);
      if (Math.abs(dy) >= Math.abs(dx)) {
        const dist = Math.min(Math.floor(devH * 0.38), Math.max(Math.floor(devH * 0.14), Math.round(Math.abs(dy) * 1.4)));
        const dir = dy > 0 ? 1 : -1;
        const y1 = Math.min(devH - 8, Math.max(8, cy + dir * Math.floor(dist / 2)));
        const y2 = Math.min(devH - 8, Math.max(8, cy - dir * Math.floor(dist / 2)));
        await postControl('/swipe', { x1: cx, y1, x2: cx, y2, duration_ms: 220 });
      } else {
        const dist = Math.min(Math.floor(devW * 0.42), Math.max(Math.floor(devW * 0.18), Math.round(Math.abs(dx) * 1.4)));
        const dir = dx > 0 ? 1 : -1;
        const x1 = Math.min(devW - 8, Math.max(8, cx + dir * Math.floor(dist / 2)));
        const x2 = Math.min(devW - 8, Math.max(8, cx - dir * Math.floor(dist / 2)));
        await postControl('/swipe', { x1, y1: cy, x2, y2: cy, duration_ms: 220 });
      }
    } finally {
      wheelBusy = false;
    }
  }, 120);
}, { passive: false });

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
    transport: String,
    last_frame_at: Option<Instant>,
    last_healthy_at: Option<Instant>,
    privacy_blank: bool,
    privacy_label: String,
    privacy_jpeg: Vec<u8>,
}

impl SharedMirrorState {
    fn active_jpeg(&self) -> (&[u8], bool) {
        if self.privacy_blank {
            (&self.privacy_jpeg, true)
        } else {
            (&self.jpeg, false)
        }
    }
}

fn render_privacy_jpeg(width: u32, height: u32, quality: u8) -> Vec<u8> {
    let w = if width > 0 {
        width.clamp(160, 720)
    } else {
        360
    };
    let h = if height > 0 {
        height.clamp(240, 1280)
    } else {
        780
    };
    let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([11, 17, 32]));
    let cx = w / 2;
    let cy = h / 2;
    let bw = (w / 3).max(48);
    let bh = (bw * 3 / 4).max(36);
    let x0 = cx.saturating_sub(bw / 2);
    let y0 = cy.saturating_sub(bh / 4);
    for y in y0..(y0 + bh).min(h) {
        for x in x0..(x0 + bw).min(w) {
            let border = x < x0 + 3 || x + 3 >= x0 + bw || y < y0 + 3 || y + 3 >= y0 + bh;
            let px = if border {
                image::Rgb([245, 158, 11])
            } else {
                image::Rgb([30, 41, 59])
            };
            img.put_pixel(x, y, px);
        }
    }
    let sr = (bw / 3).max(14);
    let scy = y0 as i32;
    let cxi = cx as i32;
    for dy in 0..=(sr as i32) {
        for dx in -(sr as i32)..=(sr as i32) {
            let px_x = cxi + dx;
            let px_y = scy - dy;
            if px_x < 0 || px_y < 0 || px_x >= w as i32 || px_y >= h as i32 {
                continue;
            }
            let dist = (((dx * dx) + (dy * dy)) as f64).sqrt();
            if (dist - sr as f64).abs() <= 2.5 {
                img.put_pixel(px_x as u32, px_y as u32, image::Rgb([245, 158, 11]));
            }
        }
    }
    encode_jpeg(&DynamicImage::ImageRgb8(img), quality.clamp(40, 85)).unwrap_or_default()
}

/// Platform-agnostic live mirror backend (Android ADB / physical iPhone CoreDevice / iOS Simulator).
pub trait MirrorBackend: Send + Sync + 'static {
    fn serial(&self) -> &str;
    fn platform(&self) -> &str;
    fn capture_frame(&self) -> Result<DynamicImage>;
    fn current_app_pkg(&self) -> Option<String>;
    fn tap(&self, x: i32, y: i32) -> Result<()>;
    fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u32) -> Result<()>;
    fn key(&self, key: &str) -> Result<()>;
    fn type_text(&self, text: &str, enter: bool) -> Result<()>;

    /// Optional hardware-accelerated continuous JPEG stream producer (returns `true` once
    /// streaming ran cleanly until `stop` was signaled; returns `false` to fall back to polling).
    fn run_fast_stream(
        &self,
        _cfg: &MirrorConfig,
        _device_size: (u32, u32),
        _stop: Arc<AtomicBool>,
        _on_jpeg: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
        _on_heartbeat: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        false
    }
}

fn find_ffmpeg_bin() -> Option<String> {
    let candidates = if cfg!(windows) {
        vec!["ffmpeg.exe", "ffmpeg"]
    } else {
        vec![
            "ffmpeg",
            "/opt/homebrew/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
        ]
    };
    for cand in candidates {
        if Command::new(cand)
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(cand.to_string());
        }
    }
    None
}

/// Stream JPEG frames (`0xFF 0xD8` .. `0xFF 0xD9`) out of an `ffmpeg -f mjpeg pipe:1` reader.
pub fn read_mjpeg_frames<R: Read>(
    mut reader: R,
    stop: &AtomicBool,
    mut on_frame: impl FnMut(Vec<u8>),
) -> usize {
    let mut chunk = [0u8; 16384];
    let mut buf: Vec<u8> = Vec::with_capacity(65536);
    let mut emitted = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        // Guard against unbounded memory if stream is malformed.
        if buf.len() > 8 * 1024 * 1024 {
            buf.clear();
            continue;
        }
        loop {
            let Some(soi) = buf.windows(2).position(|w| w == [0xFF, 0xD8]) else {
                if buf.len() > 1 {
                    let tail = buf[buf.len() - 1];
                    buf.clear();
                    buf.push(tail);
                }
                break;
            };
            if soi > 0 {
                buf.drain(..soi);
            }
            let Some(eoi_rel) = buf[2..].windows(2).position(|w| w == [0xFF, 0xD9]) else {
                break;
            };
            let end = 2 + eoi_rel + 2;
            let frame: Vec<u8> = buf.drain(..end).collect();
            on_frame(frame);
            emitted += 1;
        }
    }
    emitted
}

pub struct AndroidMirrorBackend<A: AdbClient + Clone + Send + Sync + 'static> {
    adb: A,
    dev: ResolvedDevice,
    store: DeviceStateStore,
}

impl<A: AdbClient + Clone + Send + Sync + 'static> AndroidMirrorBackend<A> {
    pub fn new(adb: A, dev: ResolvedDevice, store: DeviceStateStore) -> Self {
        Self { adb, dev, store }
    }
}

impl<A: AdbClient + Clone + Send + Sync + 'static> MirrorBackend for AndroidMirrorBackend<A> {
    fn serial(&self) -> &str {
        &self.dev.serial
    }

    fn platform(&self) -> &str {
        "android"
    }

    fn capture_frame(&self) -> Result<DynamicImage> {
        capture_pil_image(&self.adb, &self.dev.serial, 6.0).map(|(img, _)| img)
    }

    fn current_app_pkg(&self) -> Option<String> {
        self.adb
            .screen_meta(&self.dev.serial, 4.0)
            .ok()
            .map(|m| m.app_pkg)
    }

    fn tap(&self, x: i32, y: i32) -> Result<()> {
        let (xs, ys) = (x.to_string(), y.to_string());
        self.adb
            .shell_args(&self.dev.serial, &["input", "tap", &xs, &ys], 5.0, true)?;
        Ok(())
    }

    fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u32) -> Result<()> {
        let (a, b, c, d, ms) = (
            x1.to_string(),
            y1.to_string(),
            x2.to_string(),
            y2.to_string(),
            duration_ms.to_string(),
        );
        self.adb.shell_args(
            &self.dev.serial,
            &["input", "swipe", &a, &b, &c, &d, &ms],
            8.0,
            true,
        )?;
        Ok(())
    }

    fn key(&self, key: &str) -> Result<()> {
        let drv = PhoneDriver::new(&self.adb, self.dev.clone(), self.store.clone());
        drv.press_key(key).map(|_| ())
    }

    fn type_text(&self, text: &str, enter: bool) -> Result<()> {
        let drv = PhoneDriver::new(&self.adb, self.dev.clone(), self.store.clone());
        drv.type_text(text, None, false, enter, true, false)
            .map(|_| ())
    }

    fn run_fast_stream(
        &self,
        cfg: &MirrorConfig,
        device_size: (u32, u32),
        stop: Arc<AtomicBool>,
        on_jpeg: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
        on_heartbeat: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        if cfg.grid {
            return false;
        }
        let Some(adb_bin) = self.adb.adb_exe() else {
            return false;
        };
        let Some(ffmpeg_bin) = find_ffmpeg_bin() else {
            return false;
        };
        let (dw, dh) = device_size;
        if dw < 64 || dh < 64 {
            return false;
        }
        // Many mobile AVC hardware encoders prefer dimensions divisible by 8.
        let (mut sw, mut sh) = if cfg.max_dim > 0 && dw.max(dh) > cfg.max_dim {
            let sc = cfg.max_dim as f64 / dw.max(dh) as f64;
            (
                ((dw as f64 * sc).round() as u32).max(64),
                ((dh as f64 * sc).round() as u32).max(64),
            )
        } else {
            (dw, dh)
        };
        sw = (sw & !7).max(64);
        sh = (sh & !7).max(64);
        let size_arg = format!("{sw}x{sh}");
        let qv = (((100u32.saturating_sub(cfg.quality.clamp(1, 95) as u32)) * 29) / 99 + 2)
            .clamp(2, 31)
            .to_string();
        let min_frame_gap = Duration::from_secs_f64(1.0 / cfg.fps.clamp(1, 30) as f64);
        // Android 13+ (API >= 33) supports `--time-limit 0` (unlimited, avoiding 180s restarts).
        let sdk_int = self
            .adb
            .getprop(&self.dev.serial, "ro.build.version.sdk", 3.0)
            .parse::<u32>()
            .unwrap_or(0);
        let time_limit = if sdk_int >= 33 { "0" } else { "180" };

        let mut total_emitted = 0usize;
        while !stop.load(Ordering::Relaxed) {
            let mut adb_cmd = Command::new(adb_bin);
            let ep = self.adb.endpoint();
            if ep.host != "127.0.0.1" {
                adb_cmd.args(["-H", &ep.host]);
            }
            if ep.port != 5037 {
                adb_cmd.args(["-P", &ep.port.to_string()]);
            }
            adb_cmd
                .args([
                    "-s",
                    &self.dev.serial,
                    "exec-out",
                    "screenrecord",
                    "--output-format=h264",
                    "--time-limit",
                    time_limit,
                    "--size",
                    &size_arg,
                    "--bit-rate",
                    "4000000",
                    "-",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());

            let Ok(mut adb_child) = adb_cmd.spawn() else {
                return total_emitted > 0;
            };
            let Some(adb_stdout) = adb_child.stdout.take() else {
                let _ = adb_child.kill();
                let _ = adb_child.wait();
                return total_emitted > 0;
            };

            let Ok(mut ff_child) = Command::new(&ffmpeg_bin)
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-flags",
                    "low_delay",
                    "-probesize",
                    "32768",
                    "-analyzeduration",
                    "100000",
                    "-threads",
                    "1",
                    "-f",
                    "h264",
                    "-i",
                    "pipe:0",
                    "-fps_mode",
                    "passthrough",
                    "-strict",
                    "unofficial",
                    "-flush_packets",
                    "1",
                    "-f",
                    "mjpeg",
                    "-q:v",
                    &qv,
                    "pipe:1",
                ])
                .stdin(Stdio::from(adb_stdout))
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                let _ = adb_child.kill();
                let _ = adb_child.wait();
                return total_emitted > 0;
            };

            let Some(ff_stdout) = ff_child.stdout.take() else {
                let _ = ff_child.kill();
                let _ = adb_child.kill();
                let _ = ff_child.wait();
                let _ = adb_child.wait();
                return total_emitted > 0;
            };

            let seg_done = Arc::new(AtomicBool::new(false));
            let seg_done_w = seg_done.clone();
            let stop_w = stop.clone();
            let hb_w = on_heartbeat.clone();
            let adb_handle = Arc::new(Mutex::new(adb_child));
            let ff_handle = Arc::new(Mutex::new(ff_child));
            let adb_w = adb_handle.clone();
            let ff_w = ff_handle.clone();
            let killer = thread::spawn(move || {
                let mut ticks = 0u32;
                // Mark stream healthy immediately on segment start.
                hb_w();
                while !seg_done_w.load(Ordering::Relaxed) {
                    if stop_w.load(Ordering::Relaxed) {
                        if let Ok(mut c) = adb_w.lock() {
                            let _ = c.kill();
                        }
                        if let Ok(mut c) = ff_w.lock() {
                            let _ = c.kill();
                        }
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                    ticks += 1;
                    if ticks.is_multiple_of(10) {
                        // Refresh freshness every 500ms while stream is alive on static VFR screens.
                        hb_w();
                    }
                }
            });

            let seg_started = Instant::now();
            let mut last_emit = Instant::now() - min_frame_gap;
            let seg_frames = read_mjpeg_frames(ff_stdout, &stop, |jpeg| {
                if last_emit.elapsed() >= min_frame_gap {
                    last_emit = Instant::now();
                    on_jpeg(jpeg);
                }
            });
            seg_done.store(true, Ordering::Relaxed);
            let _ = killer.join();
            if let Ok(mut c) = ff_handle.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
            if let Ok(mut c) = adb_handle.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
            total_emitted += seg_frames;
            if seg_frames == 0 && seg_started.elapsed() < Duration::from_secs(5) {
                // `screenrecord --output-format=h264` unsupported or blocked (e.g. FLAG_SECURE):
                // fall back cleanly to `screencap -p` polling.
                return false;
            }
        }
        total_emitted > 0
    }
}

#[cfg(feature = "ios")]
pub struct IosMirrorBackend {
    drv: crate::ios::driver::IosDriver,
}

#[cfg(feature = "ios")]
impl IosMirrorBackend {
    pub fn new(drv: crate::ios::driver::IosDriver) -> Self {
        Self { drv }
    }
}

#[cfg(feature = "ios")]
impl MirrorBackend for IosMirrorBackend {
    fn serial(&self) -> &str {
        &self.drv.info.udid
    }

    fn platform(&self) -> &str {
        self.drv.info.platform.as_str()
    }

    fn capture_frame(&self) -> Result<DynamicImage> {
        self.drv.capture_image()
    }

    fn current_app_pkg(&self) -> Option<String> {
        None
    }

    fn tap(&self, x: i32, y: i32) -> Result<()> {
        self.drv.tap(&format!("{x},{y}"), None, false).map(|_| ())
    }

    fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u32) -> Result<()> {
        self.drv.swipe_raw(x1, y1, x2, y2, duration_ms).map(|_| ())
    }

    fn key(&self, key: &str) -> Result<()> {
        self.drv.key(key).map(|_| ())
    }

    fn type_text(&self, text: &str, enter: bool) -> Result<()> {
        self.drv.type_text(text, None, false, enter).map(|_| ())
    }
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
    /// Emit a single machine-readable JSON readiness line to stdout immediately upon binding.
    pub emit_ready_json: bool,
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

struct StreamRegistry {
    next_id: AtomicU64,
    active: Mutex<VecDeque<(u64, Arc<AtomicBool>)>>,
}

impl StreamRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active: Mutex::new(VecDeque::new()),
        }
    }

    /// Register a new `/stream` client; if at `MAX_STREAM_CLIENTS`, evict the oldest client
    /// instead of failing the new tab/reload with 503.
    fn register(&self, notify: &(Mutex<u64>, Condvar)) -> (u64, Arc<AtomicBool>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut evicted = false;
        if let Ok(mut q) = self.active.lock() {
            while q.len() >= MAX_STREAM_CLIENTS {
                if let Some((_, old_cancel)) = q.pop_front() {
                    old_cancel.store(true, Ordering::Relaxed);
                    evicted = true;
                }
            }
            q.push_back((id, cancel.clone()));
        }
        if evicted {
            let (lock, cvar) = notify;
            let _g = lock.lock();
            cvar.notify_all();
        }
        (id, cancel)
    }

    fn unregister(&self, id: u64) {
        if let Ok(mut q) = self.active.lock()
            && let Some(pos) = q.iter().position(|(sid, _)| *sid == id)
        {
            q.remove(pos);
        }
    }

    fn count(&self) -> usize {
        self.active.lock().map(|q| q.len()).unwrap_or(0)
    }
}

struct StreamRegGuard {
    registry: Arc<StreamRegistry>,
    id: u64,
}

impl Drop for StreamRegGuard {
    fn drop(&mut self) {
        self.registry.unregister(self.id);
    }
}

/// Non-blocking TCP FIN/RST check so closed/reloaded browser tabs or half-closed proxies are
/// reaped within <=100ms even on a static VFR screen (preventing `CLOSE_WAIT` zombies).
fn is_peer_closed(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    let closed = match stream.peek(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) =>
        {
            false
        }
        Err(_) => true,
    };
    let _ = stream.set_nonblocking(false);
    closed
}

struct MirrorContext<B: MirrorBackend> {
    shared: Arc<RwLock<SharedMirrorState>>,
    frame_notify: Arc<(Mutex<u64>, Condvar)>,
    stop: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    streams: Arc<StreamRegistry>,
    backend: Arc<B>,
    store: DeviceStateStore,
    bind: String,
    actual_port: u16,
    loopback_only: bool,
    interactive: bool,
    quality: u8,
    control_token: String,
}

struct AtomicDecrement(Arc<AtomicUsize>);
impl Drop for AtomicDecrement {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared security gate for token-authenticated POST endpoints (works for both browser requests
/// with same-origin `Origin` and native HTTP clients that omit `Origin`).
fn validate_token_post<B: MirrorBackend>(
    req: &ParsedHttpRequest,
    ctx: &MirrorContext<B>,
    stream: &mut TcpStream,
) -> Option<Value> {
    if req.token != ctx.control_token {
        write_http_response(
            stream,
            "403 Forbidden",
            "application/json",
            "",
            br#"{"ok":false,"error":"invalid control token"}"#,
        );
        return None;
    }
    if !req
        .content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        write_http_response(
            stream,
            "415 Unsupported Media Type",
            "application/json",
            "",
            br#"{"ok":false,"error":"content-type must be application/json"}"#,
        );
        return None;
    }
    if !req.origin.is_empty()
        && !is_allowed_origin(&req.origin, &ctx.bind, ctx.actual_port, ctx.loopback_only)
    {
        write_http_response(
            stream,
            "403 Forbidden",
            "application/json",
            "",
            br#"{"ok":false,"error":"origin forbidden"}"#,
        );
        return None;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&req.body) else {
        write_http_response(
            stream,
            "400 Bad Request",
            "application/json",
            "",
            br#"{"ok":false,"error":"invalid json body"}"#,
        );
        return None;
    };
    Some(v)
}

fn validate_interactive_post<B: MirrorBackend>(
    req: &ParsedHttpRequest,
    ctx: &MirrorContext<B>,
    stream: &mut TcpStream,
) -> Option<(u32, u32, Value)> {
    if !ctx.interactive {
        write_http_response(
            stream,
            "403 Forbidden",
            "application/json",
            "",
            br#"{"ok":false,"error":"mirror is read-only"}"#,
        );
        return None;
    }
    let v = validate_token_post(req, ctx, stream)?;
    let (dw, dh, stale) = ctx
        .shared
        .read()
        .ok()
        .map(|s| {
            let health_ts = s.last_healthy_at.or(s.last_frame_at);
            let stale = health_ts.is_none_or(|t| t.elapsed().as_secs_f64() > FRAME_STALE_SECS);
            (s.device_width, s.device_height, stale)
        })
        .unwrap_or((0, 0, true));
    if stale || dw == 0 || dh == 0 {
        write_http_response(
            stream,
            "503 Service Unavailable",
            "application/json",
            "",
            br#"{"ok":false,"error":"frame stale or unavailable"}"#,
        );
        return None;
    }
    Some((dw, dh, v))
}

fn handle_client<B: MirrorBackend>(mut stream: TcpStream, ctx: Arc<MirrorContext<B>>) {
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

    let req_path = req.path.split('?').next().unwrap_or(req.path.as_str());
    match (req.method.as_str(), req_path) {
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
            let (jpeg, seq, blanked) = ctx
                .shared
                .read()
                .ok()
                .map(|s| {
                    let (bytes, b) = s.active_jpeg();
                    (bytes.to_vec(), s.seq, b)
                })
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
            let extra = if blanked {
                format!("X-Frame-Seq: {seq}\r\nX-Privacy-Blanked: 1\r\n")
            } else {
                format!("X-Frame-Seq: {seq}\r\n")
            };
            write_http_response(&mut stream, "200 OK", "image/jpeg", &extra, &jpeg);
        }
        ("GET", "/state.json") => {
            let (
                seq,
                dw,
                dh,
                app,
                fps,
                transport,
                frame_age_ms,
                stale,
                privacy_blank,
                privacy_label,
            ) = ctx
                .shared
                .read()
                .ok()
                .map(|s| {
                    let age = s.last_frame_at.map(|t| t.elapsed().as_secs_f64());
                    let health_ts = s.last_healthy_at.or(s.last_frame_at);
                    let stale =
                        health_ts.is_none_or(|t| t.elapsed().as_secs_f64() > FRAME_STALE_SECS);
                    (
                        s.seq,
                        s.device_width,
                        s.device_height,
                        s.app_pkg.clone(),
                        s.fps,
                        s.transport.clone(),
                        age.map(|a| (a * 1000.0).round() as u64),
                        stale,
                        s.privacy_blank,
                        s.privacy_label.clone(),
                    )
                })
                .unwrap_or((
                    0,
                    0,
                    0,
                    String::new(),
                    0.0,
                    String::new(),
                    None,
                    true,
                    false,
                    String::new(),
                ));

            // Strictly non-mutating read of refs.json, filtered to latest generation + current app.
            // Suppressed while privacy blanking is active so sensitive field labels aren't leaked.
            let refs: Vec<Value> = if privacy_blank {
                Vec::new()
            } else {
                ctx.store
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
                    .unwrap_or_default()
            };

            let events = if privacy_blank {
                Vec::new()
            } else {
                ctx.store.load_ui_events()
            };
            let payload = json!({
                "serial": ctx.backend.serial(),
                "platform": ctx.backend.platform(),
                "transport": transport,
                "seq": seq,
                "device_width": dw,
                "device_height": dh,
                "app_pkg": app,
                "fps": fps,
                "frame_age_ms": frame_age_ms,
                "stale": stale,
                "active_streams": ctx.streams.count(),
                "interactive": ctx.interactive,
                "privacy_blank": privacy_blank,
                "privacy_label": privacy_label,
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
            let (stream_id, cancel) = ctx.streams.register(&ctx.frame_notify);
            let _stream_guard = StreamRegGuard {
                registry: ctx.streams.clone(),
                id: stream_id,
            };
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
            if stream.write_all(hdr.as_bytes()).is_err() {
                return;
            }
            let mut last_seq = 0u64;
            let mut last_sent = Instant::now();
            let (lock, cvar) = &*ctx.frame_notify;
            while !ctx.stop.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                if is_peer_closed(&stream) {
                    break;
                }
                let keepalive_due =
                    last_seq > 0 && last_sent.elapsed().as_secs_f64() >= STREAM_KEEPALIVE_SECS;
                let maybe = ctx.shared.read().ok().and_then(|s| {
                    let (bytes, _) = s.active_jpeg();
                    if !bytes.is_empty() && (s.seq != last_seq || keepalive_due) {
                        Some((s.seq, bytes.to_vec()))
                    } else {
                        None
                    }
                });
                if let Some((seq, jpeg)) = maybe {
                    last_seq = seq;
                    last_sent = Instant::now();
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
                } else if let Ok(guard) = lock.lock() {
                    if *guard == last_seq
                        && !cancel.load(Ordering::Relaxed)
                        && !ctx.stop.load(Ordering::Relaxed)
                    {
                        let _ = cvar.wait_timeout(guard, Duration::from_millis(100));
                    }
                } else {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        ("POST", "/tap") => {
            let Some((dw, dh, v)) = validate_interactive_post(&req, &ctx, &mut stream) else {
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
            match ctx.backend.tap(x as i32, y as i32) {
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
        ("POST", "/swipe") => {
            let Some((dw, dh, v)) = validate_interactive_post(&req, &ctx, &mut stream) else {
                return;
            };
            let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                v["x1"].as_i64(),
                v["y1"].as_i64(),
                v["x2"].as_i64(),
                v["y2"].as_i64(),
            ) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"invalid swipe coords"}"#,
                );
                return;
            };
            if x1 < 0
                || y1 < 0
                || x2 < 0
                || y2 < 0
                || x1 >= dw as i64
                || y1 >= dh as i64
                || x2 >= dw as i64
                || y2 >= dh as i64
            {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"swipe coords out of device bounds"}"#,
                );
                return;
            }
            let dur = v["duration_ms"].as_u64().unwrap_or(260).clamp(50, 5000) as u32;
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
            match ctx
                .backend
                .swipe(x1 as i32, y1 as i32, x2 as i32, y2 as i32, dur)
            {
                Ok(_) => {
                    ctx.store
                        .record_ui_event("swipe", x2 as i32, y2 as i32, Some("mirror"));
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
        ("POST", "/key") => {
            let Some((_, _, v)) = validate_interactive_post(&req, &ctx, &mut stream) else {
                return;
            };
            let Some(key) = v["key"]
                .as_str()
                .map(str::trim)
                .filter(|k| !k.is_empty() && k.len() <= 64)
            else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"invalid key"}"#,
                );
                return;
            };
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
            match ctx.backend.key(key) {
                Ok(_) => {
                    ctx.store.record_ui_event("key", 0, 0, Some(key));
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
        ("POST", "/type") => {
            let Some((_, _, v)) = validate_interactive_post(&req, &ctx, &mut stream) else {
                return;
            };
            let Some(text) = v["text"]
                .as_str()
                .filter(|t| !t.is_empty() && t.len() <= 2048)
            else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"invalid text"}"#,
                );
                return;
            };
            let enter = v["enter"].as_bool().unwrap_or(false);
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
            match ctx.backend.type_text(text, enter) {
                Ok(_) => {
                    ctx.store.record_ui_event("type", 0, 0, Some("mirror"));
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
        ("POST", "/privacy") => {
            let Some(v) = validate_token_post(&req, &ctx, &mut stream) else {
                return;
            };
            let Some(blank) = v["blank"].as_bool() else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    "",
                    br#"{"ok":false,"error":"missing boolean `blank` field"}"#,
                );
                return;
            };
            let raw_label = v["label"].as_str().unwrap_or("");
            let clean_label: String = raw_label
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
                .trim()
                .to_string();
            let label = if blank && clean_label.is_empty() {
                "Privacy mode".to_string()
            } else if blank {
                clean_label
            } else {
                String::new()
            };

            let (dw, dh) = ctx
                .shared
                .read()
                .map(|s| (s.device_width, s.device_height))
                .unwrap_or((360, 780));
            let shield = if blank {
                render_privacy_jpeg(dw, dh, ctx.quality)
            } else {
                Vec::new()
            };
            let new_seq = if let Ok(mut st) = ctx.shared.write() {
                st.privacy_blank = blank;
                st.privacy_label = label.clone();
                if blank {
                    st.privacy_jpeg = shield;
                } else {
                    st.privacy_jpeg.clear();
                }
                st.seq += 1;
                st.seq
            } else {
                0
            };
            if new_seq > 0 {
                let (lock, cvar) = &*ctx.frame_notify;
                if let Ok(mut g) = lock.lock() {
                    *g = new_seq;
                    cvar.notify_all();
                }
            }
            let body = json!({
                "ok": true,
                "privacy_blank": blank,
                "privacy_label": label,
                "seq": new_seq,
            })
            .to_string();
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json",
                "",
                body.as_bytes(),
            );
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
    let backend = AndroidMirrorBackend::new(adb, dev, store.clone());
    run_mirror_server_with_backend(backend, store, cfg)
}

pub fn run_mirror_server_with_backend<B: MirrorBackend>(
    backend: B,
    store: DeviceStateStore,
    cfg: MirrorConfig,
) -> Result<Value> {
    if !(1..=30).contains(&cfg.fps) {
        return Err(PhontrolError::validation(
            "invalid_fps",
            "--fps must be between 1 and 30.",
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
    run_mirror_on_listener_with_backend(backend, store, cfg, listener, None)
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
    let backend = AndroidMirrorBackend::new(adb, dev, store.clone());
    run_mirror_on_listener_with_backend(backend, store, cfg, listener, ready_tx)
}

/// Serve any `MirrorBackend` (Android, physical iPhone CoreDevice, or iOS Simulator) on a bound listener.
pub fn run_mirror_on_listener_with_backend<B: MirrorBackend>(
    backend: B,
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
        "phontrol mirror listening on {url} (device={}, platform={}, mode={})",
        backend.serial(),
        backend.platform(),
        if cfg.interactive {
            "interactive"
        } else {
            "read-only"
        }
    );
    if cfg.emit_ready_json {
        let ready = json!({
            "ok": true,
            "event": "ready",
            "url": format!("{url}/"),
            "stream_url": format!("{url}/stream"),
            "state_url": format!("{url}/state.json"),
            "frame_url": format!("{url}/frame.jpg"),
            "privacy_url": format!("{url}/privacy"),
            "token": control_token,
            "serial": backend.serial(),
            "platform": backend.platform(),
            "interactive": cfg.interactive,
        });
        println!("{ready}");
        let _ = std::io::stdout().flush();
    }

    if let Some(tx) = ready_tx {
        let _ = tx.send((actual_port, control_token.clone()));
    }

    let backend = Arc::new(backend);
    let shared = Arc::new(RwLock::new(SharedMirrorState::default()));
    let frame_notify = Arc::new((Mutex::new(0u64), Condvar::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let active_conns = Arc::new(AtomicUsize::new(0));
    let streams = Arc::new(StreamRegistry::new());

    let ctx = Arc::new(MirrorContext {
        shared: shared.clone(),
        frame_notify: frame_notify.clone(),
        stop: stop.clone(),
        active_conns: active_conns.clone(),
        streams,
        backend: backend.clone(),
        store: store.clone(),
        bind: cfg.bind.clone(),
        actual_port,
        loopback_only,
        interactive: cfg.interactive,
        quality: cfg.quality,
        control_token,
    });

    // Background capture thread so multiple browser tabs share one capture pipeline.
    let cap_shared = shared.clone();
    let cap_notify = frame_notify.clone();
    let cap_stop = stop.clone();
    let cap_backend = backend.clone();
    let cap_store = store;
    let cap_cfg = cfg.clone();
    let cap_handle = thread::spawn(move || {
        let notify_seq = |seq: u64| {
            let (lock, cvar) = &*cap_notify;
            if let Ok(mut g) = lock.lock() {
                *g = seq;
                cvar.notify_all();
            }
        };

        // 1. Capture one initial snapshot immediately so `/frame.jpg`, `/stream`, and dimensions
        // are ready right away (even if the screen is static).
        let mut device_size: (u32, u32) = (0, 0);
        let mut cached_app = cap_backend.current_app_pkg().unwrap_or_default();
        if let Ok(img) = cap_backend.capture_frame() {
            let (dw, dh) = (img.width(), img.height());
            device_size = (dw, dh);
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
                if let Ok(mut st) = cap_shared.write() {
                    let now = Instant::now();
                    st.jpeg = jpeg;
                    st.seq = 1;
                    st.device_width = dw;
                    st.device_height = dh;
                    st.app_pkg = cached_app.clone();
                    st.fps = 1.0;
                    st.transport = "poll".to_string();
                    st.last_frame_at = Some(now);
                    st.last_healthy_at = Some(now);
                }
                notify_seq(1);
            }
        }

        // 2. Try fast hardware-accelerated continuous stream (e.g. Android H.264 -> MJPEG).
        if !cap_stop.load(Ordering::Relaxed) && device_size.0 > 0 && device_size.1 > 0 {
            let fast_shared = cap_shared.clone();
            let fast_notify = cap_notify.clone();
            let fast_store = cap_store.clone();
            let fast_backend = cap_backend.clone();
            let fps_cap = cap_cfg.fps as f64;
            let last_t = Arc::new(Mutex::new(Instant::now()));
            let last_meta = Arc::new(Mutex::new(Instant::now()));
            let last_mark = Arc::new(Mutex::new(Instant::now()));
            let on_jpeg: Arc<dyn Fn(Vec<u8>) + Send + Sync> = Arc::new(move |jpeg: Vec<u8>| {
                let now = Instant::now();
                let dt = last_t
                    .lock()
                    .map(|mut t| {
                        let d = now.duration_since(*t).as_secs_f64().max(0.001);
                        *t = now;
                        d
                    })
                    .unwrap_or(0.1);
                let new_seq = if let Ok(mut st) = fast_shared.write() {
                    st.seq += 1;
                    st.jpeg = jpeg;
                    st.transport = "h264".to_string();
                    st.fps = (st.fps * 0.7 + (1.0 / dt).min(fps_cap) * 0.3).min(fps_cap);
                    st.last_frame_at = Some(now);
                    st.last_healthy_at = Some(now);
                    st.seq
                } else {
                    0
                };
                if new_seq > 0 {
                    let (lock, cvar) = &*fast_notify;
                    if let Ok(mut g) = lock.lock() {
                        *g = new_seq;
                        cvar.notify_all();
                    }
                }
            });
            let hb_shared = cap_shared.clone();
            let on_heartbeat: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if last_mark
                    .lock()
                    .is_ok_and(|t| t.elapsed() >= Duration::from_secs(30))
                {
                    fast_store.set_mirror_active(true);
                    if let Ok(mut t) = last_mark.lock() {
                        *t = Instant::now();
                    }
                }
                let updated_app = if last_meta
                    .lock()
                    .is_ok_and(|t| t.elapsed() >= Duration::from_secs(2))
                {
                    if let Ok(mut t) = last_meta.lock() {
                        *t = Instant::now();
                    }
                    fast_backend.current_app_pkg()
                } else {
                    None
                };
                if let Ok(mut st) = hb_shared.write() {
                    st.transport = "h264".to_string();
                    st.last_healthy_at = Some(Instant::now());
                    if let Some(app) = updated_app {
                        st.app_pkg = app;
                    }
                }
            });
            if cap_backend.run_fast_stream(
                &cap_cfg,
                device_size,
                cap_stop.clone(),
                on_jpeg,
                on_heartbeat,
            ) {
                return;
            }
        }

        // 3. Universal high-throughput frame polling fallback (iOS CoreDevice, iOS Simulator,
        // Android with --grid, or environments without host ffmpeg).
        let interval = Duration::from_secs_f64(1.0 / cap_cfg.fps as f64);
        let mut seq = cap_shared.read().map(|s| s.seq).unwrap_or(0);
        let mut last_meta_at = Instant::now();
        let mut last_marker_at = Instant::now();
        while !cap_stop.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            if last_marker_at.elapsed() >= Duration::from_secs(30) {
                cap_store.set_mirror_active(true);
                last_marker_at = Instant::now();
            }
            if last_meta_at.elapsed() >= Duration::from_secs(1) {
                if let Some(app) = cap_backend.current_app_pkg() {
                    cached_app = app;
                }
                last_meta_at = Instant::now();
            }
            if let Ok(img) = cap_backend.capture_frame() {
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
                        let now = Instant::now();
                        st.jpeg = jpeg;
                        st.seq = seq;
                        st.device_width = dw;
                        st.device_height = dh;
                        st.app_pkg = cached_app.clone();
                        st.fps = (1.0 / dt).min(cap_cfg.fps as f64);
                        st.transport = "poll".to_string();
                        st.last_frame_at = Some(now);
                        st.last_healthy_at = Some(now);
                    }
                    notify_seq(seq);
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
    {
        let (lock, cvar) = &*frame_notify;
        if let Ok(mut g) = lock.lock() {
            *g = g.wrapping_add(1);
            cvar.notify_all();
        }
    }
    let _ = cap_handle.join();
    // Wait for all active handlers to finish cleanly before returning.
    for h in workers {
        let _ = h.join();
    }
    let (frames, transport) = shared
        .read()
        .map(|s| (s.seq, s.transport.clone()))
        .unwrap_or((0, String::new()));
    Ok(json!({
        "url": url,
        "port": actual_port,
        "platform": backend.platform(),
        "transport": transport,
        "frames_captured": frames,
        "elapsed_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
    }))
}

#[allow(dead_code)]
fn _driver_type_marker(_: &PhoneDriver<'_>) {}
