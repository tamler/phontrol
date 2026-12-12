use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::adb::{AdbClient, validate_package_name, validate_socket_name};
use crate::errors::{PhontrolError, Result};

pub const DEFAULT_CHROME_SOCKET: &str = "chrome_devtools_remote";
pub const DEFAULT_CHROME_PKG: &str = "com.android.chrome";
const MAX_CDP_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_BRIDGE_CONNS: usize = 16;
const BRIDGE_IDLE_SECS: f64 = 60.0;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn is_io_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

fn validate_timeout_sec(timeout_sec: f64) -> Result<f64> {
    if !timeout_sec.is_finite() || !(0.1..=300.0).contains(&timeout_sec) {
        return Err(PhontrolError::validation(
            "invalid_timeout",
            "--timeout must be a finite number in 0.1..=300.",
        ));
    }
    Ok(timeout_sec)
}

/// Pure-Rust RFC 3174 SHA-1 used exclusively for RFC 6455 `Sec-WebSocket-Accept` verification.
pub fn compute_ws_accept(ws_key: &str) -> String {
    let mut input = Vec::with_capacity(ws_key.len() + WS_GUID.len());
    input.extend_from_slice(ws_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());

    let bit_len = (input.len() as u64).wrapping_mul(8);
    input.push(0x80);
    while (input.len() % 64) != 56 {
        input.push(0);
    }
    input.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    for chunk in input.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    digest[0..4].copy_from_slice(&h0.to_be_bytes());
    digest[4..8].copy_from_slice(&h1.to_be_bytes());
    digest[8..12].copy_from_slice(&h2.to_be_bytes());
    digest[12..16].copy_from_slice(&h3.to_be_bytes());
    digest[16..20].copy_from_slice(&h4.to_be_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Structurally validate an HTTP/HTTPS URL, normalize the scheme to lowercase, and require a host.
pub fn validate_http_url(url: &str) -> Result<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return Err(PhontrolError::validation(
            "invalid_url",
            "URL must be non-empty and <= 8192 bytes.",
        ));
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(PhontrolError::validation(
            "invalid_url",
            "URL contains whitespace or invalid control characters.",
        ));
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(PhontrolError::validation(
            "invalid_url",
            format!("Browser URL must include http:// or https:// scheme, got {trimmed:?}."),
        ));
    };
    let norm_scheme = scheme.to_ascii_lowercase();
    if !matches!(norm_scheme.as_str(), "http" | "https") {
        return Err(PhontrolError::validation(
            "invalid_url",
            format!("Browser URL must use http:// or https:// scheme, got {trimmed:?}."),
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_part = authority.rsplit('@').next().unwrap_or("");
    let host_only = if host_part.starts_with('[') {
        host_part
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        host_part.split(':').next().unwrap_or("")
    };
    if host_only.is_empty() {
        return Err(PhontrolError::validation(
            "invalid_url",
            format!("Browser URL is missing a valid host: {trimmed:?}."),
        ));
    }
    Ok(format!("{norm_scheme}://{rest}"))
}

pub fn browser_open(
    adb: &dyn AdbClient,
    serial: &str,
    url: &str,
    pkg: Option<&str>,
) -> Result<Value> {
    let clean_url = validate_http_url(url)?;
    let target_pkg = pkg.unwrap_or(DEFAULT_CHROME_PKG);
    validate_package_name(target_pkg)?;
    let out = adb.open_uri(serial, &clean_url, None, Some(target_pkg), 15.0)?;
    Ok(json!({
        "url": clean_url,
        "package": target_pkg,
        "output": out,
    }))
}

fn read_exact_until<R: Read>(
    stream: &mut R,
    buf: &mut [u8],
    deadline: Instant,
    timeout_msg: &str,
    set_timeout: &mut impl FnMut(Duration),
) -> Result<()> {
    let mut off = 0usize;
    while off < buf.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PhontrolError::timeout(timeout_msg, None));
        }
        set_timeout(rem);
        match stream.read(&mut buf[off..]) {
            Ok(0) => {
                return Err(PhontrolError::new(
                    "ws_eof",
                    "Unexpected EOF while reading from Chrome DevTools stream.",
                ));
            }
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_io_timeout(&e) => {
                return Err(PhontrolError::timeout(timeout_msg, None));
            }
            Err(e) => {
                return Err(PhontrolError::new(
                    "ws_io_error",
                    format!("Chrome DevTools stream read failed: {e}"),
                ));
            }
        }
    }
    Ok(())
}

fn read_http_response_bounded(stream: &mut TcpStream, deadline: Instant) -> Result<(u16, Vec<u8>)> {
    let timeout_msg = "CDP HTTP request timed out.";
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut scan_from = 0usize;

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PhontrolError::timeout(timeout_msg, None));
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > MAX_CDP_BYTES {
                    return Err(PhontrolError::new(
                        "cdp_response_too_large",
                        "CDP HTTP response exceeded 16 MiB cap.",
                    ));
                }
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    let search_start = scan_from.saturating_sub(3);
                    if let Some(rel) = raw[search_start..]
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                    {
                        let pos = search_start + rel;
                        if pos > MAX_HTTP_HEADER_BYTES {
                            return Err(PhontrolError::new(
                                "cdp_protocol_error",
                                "CDP HTTP headers exceeded 16 KiB limit.",
                            ));
                        }
                        header_end = Some(pos + 4);
                        let hdr_str = std::str::from_utf8(&raw[..pos]).map_err(|_| {
                            PhontrolError::new("cdp_protocol_error", "Non-UTF8 CDP HTTP headers.")
                        })?;
                        for line in hdr_str.lines().skip(1) {
                            let Some((k, v)) = line.split_once(':') else {
                                return Err(PhontrolError::new(
                                    "cdp_protocol_error",
                                    "Malformed CDP HTTP header line.",
                                ));
                            };
                            let key = k.trim();
                            let val = v.trim();
                            if key.eq_ignore_ascii_case("content-length") {
                                if content_length.is_some() {
                                    return Err(PhontrolError::new(
                                        "cdp_protocol_error",
                                        "Duplicate Content-Length header in CDP response.",
                                    ));
                                }
                                let cl: usize = val.parse().map_err(|_| {
                                    PhontrolError::new(
                                        "cdp_protocol_error",
                                        format!("Invalid Content-Length {val:?}"),
                                    )
                                })?;
                                if cl > MAX_CDP_BYTES {
                                    return Err(PhontrolError::new(
                                        "cdp_response_too_large",
                                        "CDP Content-Length exceeds 16 MiB cap.",
                                    ));
                                }
                                content_length = Some(cl);
                            } else if key.eq_ignore_ascii_case("transfer-encoding")
                                && val.to_ascii_lowercase().contains("chunked")
                            {
                                is_chunked = true;
                            }
                        }
                        if is_chunked && content_length.is_some() {
                            return Err(PhontrolError::new(
                                "cdp_protocol_error",
                                "Conflicting Transfer-Encoding and Content-Length in CDP response.",
                            ));
                        }
                    } else if raw.len() > MAX_HTTP_HEADER_BYTES {
                        return Err(PhontrolError::new(
                            "cdp_protocol_error",
                            "CDP HTTP headers exceeded 16 KiB limit.",
                        ));
                    } else {
                        scan_from = raw.len();
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_length)
                    && raw.len().saturating_sub(he) >= cl
                {
                    break;
                }
                if let Some(he) = header_end
                    && is_chunked
                    && raw[he..].ends_with(b"0\r\n\r\n")
                {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_io_timeout(&e) => {
                return Err(PhontrolError::timeout(timeout_msg, None));
            }
            Err(e) => {
                return Err(PhontrolError::new(
                    "cdp_io_error",
                    format!("CDP HTTP read failed: {e}"),
                ));
            }
        }
    }

    let Some(he) = header_end else {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            "Incomplete CDP HTTP response (is Chrome open on the device?).",
        ));
    };
    let status_line = std::str::from_utf8(&raw[..he])
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body_slice = &raw[he..];
    let body = if is_chunked {
        decode_http_chunked_strict(body_slice)?
    } else if let Some(cl) = content_length {
        if body_slice.len() < cl {
            return Err(PhontrolError::new(
                "cdp_protocol_error",
                format!(
                    "Truncated CDP HTTP body: expected {cl} bytes, got {}.",
                    body_slice.len()
                ),
            ));
        }
        body_slice[..cl].to_vec()
    } else {
        body_slice.to_vec()
    };
    Ok((status_code, body))
}

fn decode_http_chunked_strict(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut saw_terminator = false;
    while i < data.len() {
        let Some(rel) = data[i..].windows(2).position(|w| w == b"\r\n") else {
            return Err(PhontrolError::new(
                "cdp_protocol_error",
                "Incomplete chunk header in CDP response.",
            ));
        };
        let size_line = std::str::from_utf8(&data[i..i + rel])
            .map_err(|_| PhontrolError::new("cdp_protocol_error", "Non-UTF8 chunk size."))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let sz = usize::from_str_radix(size_line, 16).map_err(|_| {
            PhontrolError::new(
                "cdp_protocol_error",
                format!("Invalid chunked size {size_line:?}"),
            )
        })?;
        i += rel + 2;
        if sz == 0 {
            if data.get(i..i + 2) != Some(b"\r\n") {
                return Err(PhontrolError::new(
                    "cdp_protocol_error",
                    "Missing trailing CRLF after terminal 0-size chunk.",
                ));
            }
            saw_terminator = true;
            break;
        }
        let end = i
            .checked_add(sz)
            .and_then(|v| v.checked_add(2))
            .ok_or_else(|| PhontrolError::new("cdp_protocol_error", "Chunk size overflow."))?;
        if end > data.len() || out.len().saturating_add(sz) > MAX_CDP_BYTES {
            return Err(PhontrolError::new(
                "cdp_protocol_error",
                "Truncated or oversized chunked CDP response.",
            ));
        }
        if &data[i + sz..i + sz + 2] != b"\r\n" {
            return Err(PhontrolError::new(
                "cdp_protocol_error",
                "Missing CRLF terminator after chunk payload.",
            ));
        }
        out.extend_from_slice(&data[i..i + sz]);
        i = end;
    }
    if !saw_terminator {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            "Missing terminal 0-size chunk in CDP response.",
        ));
    }
    Ok(out)
}

fn browser_list_tabs_until(
    adb: &dyn AdbClient,
    serial: &str,
    socket_name: &str,
    deadline: Instant,
) -> Result<Value> {
    validate_socket_name(socket_name)?;
    let rem = deadline
        .saturating_duration_since(Instant::now())
        .as_secs_f64();
    if rem <= 0.0 {
        return Err(PhontrolError::timeout("CDP tab discovery timed out.", None));
    }
    let mut stream = adb
        .connect_device_localabstract(serial, socket_name, rem.min(15.0))
        .map_err(|e| {
            if e.exit_code == crate::errors::EXIT_TIMEOUT {
                return e;
            }
            PhontrolError::device(
                "cdp_unavailable",
                format!(
                    "Could not connect to mobile Chrome DevTools socket `{socket_name}` (is Chrome open on the device?): {}",
                    e.message
                ),
            )
        })?;
    let rem_w = deadline.saturating_duration_since(Instant::now());
    if rem_w.is_zero() {
        return Err(PhontrolError::timeout("CDP tab discovery timed out.", None));
    }
    let _ = stream.set_write_timeout(Some(rem_w));
    let req = "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    stream.write_all(req.as_bytes()).map_err(|e| {
        if is_io_timeout(&e) {
            PhontrolError::timeout("CDP HTTP write timed out.", None)
        } else {
            PhontrolError::new("cdp_io_error", format!("CDP write failed: {e}"))
        }
    })?;
    let (status, body) = read_http_response_bounded(&mut stream, deadline)?;
    if status != 200 {
        return Err(PhontrolError::new(
            "cdp_http_error",
            format!("Chrome DevTools /json/list returned HTTP {status}."),
        ));
    }
    let parsed: Value = serde_json::from_slice(&body).map_err(|e| {
        PhontrolError::new(
            "cdp_protocol_error",
            format!("Invalid /json/list JSON: {e}"),
        )
    })?;
    let Some(arr) = parsed.as_array() else {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            "Chrome DevTools /json/list did not return a JSON array.",
        ));
    };
    let tabs: Vec<Value> = arr
        .iter()
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        .map(|t| {
            json!({
                "id": t.get("id").cloned().unwrap_or(Value::Null),
                "title": t.get("title").cloned().unwrap_or(Value::Null),
                "url": t.get("url").cloned().unwrap_or(Value::Null),
                "ws_url": t.get("webSocketDebuggerUrl").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(json!({
        "socket": socket_name,
        "count": tabs.len(),
        "tabs": tabs,
    }))
}

pub fn browser_list_tabs(
    adb: &dyn AdbClient,
    serial: &str,
    socket_name: &str,
    timeout_sec: f64,
) -> Result<Value> {
    let t = validate_timeout_sec(timeout_sec)?;
    let deadline = Instant::now() + Duration::from_secs_f64(t);
    browser_list_tabs_until(adb, serial, socket_name, deadline)
}

fn random_16_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        return bytes;
    }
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
    bytes
}

/// Write a masked RFC 6455 client WebSocket frame.
pub fn write_ws_client_frame<W: Write>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mask = &random_16_bytes()[..4];
    let mut hdr = Vec::with_capacity(14);
    hdr.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len <= 125 {
        hdr.push(0x80 | (len as u8));
    } else if len <= 65_535 {
        hdr.push(0x80 | 126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(0x80 | 127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    hdr.extend_from_slice(mask);
    writer.write_all(&hdr)?;
    let masked: Vec<u8> = payload
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i & 3])
        .collect();
    writer.write_all(&masked)?;
    writer.flush()
}

/// Read a strict RFC 6455 WebSocket frame with deadline enforcement.
/// `expect_masked`: `Some(false)` for server->client frames (RFC 6455 §5.1), `Some(true)` for client->server.
pub fn read_ws_frame_strict<R: Read>(
    reader: &mut R,
    expect_masked: Option<bool>,
    deadline: Instant,
    set_timeout: &mut impl FnMut(Duration),
) -> Result<(bool, u8, Vec<u8>)> {
    let timeout_msg = "Chrome DevTools WebSocket timed out.";
    let mut b2 = [0u8; 2];
    read_exact_until(reader, &mut b2, deadline, timeout_msg, set_timeout)?;

    let fin = (b2[0] & 0x80) != 0;
    let rsv = b2[0] & 0x70;
    let opcode = b2[0] & 0x0f;
    let masked = (b2[1] & 0x80) != 0;
    let len_code = b2[1] & 0x7f;

    if rsv != 0 {
        return Err(PhontrolError::new(
            "ws_protocol_error",
            "WebSocket frame set unsupported RSV bits.",
        ));
    }
    if !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
        return Err(PhontrolError::new(
            "ws_protocol_error",
            format!("Unsupported WebSocket opcode 0x{opcode:x}."),
        ));
    }
    if let Some(exp) = expect_masked
        && masked != exp
    {
        return Err(PhontrolError::new(
            "ws_protocol_error",
            format!("Invalid WebSocket mask bit (masked={masked}, expected={exp})."),
        ));
    }
    let is_control = opcode >= 0x8;
    if is_control && (!fin || len_code > 125) {
        return Err(PhontrolError::new(
            "ws_protocol_error",
            "WebSocket control frame must not be fragmented or exceed 125 bytes.",
        ));
    }

    let payload_len: usize = if len_code <= 125 {
        len_code as usize
    } else if len_code == 126 {
        let mut ext = [0u8; 2];
        read_exact_until(reader, &mut ext, deadline, timeout_msg, set_timeout)?;
        let n = u16::from_be_bytes(ext) as usize;
        if n < 126 {
            return Err(PhontrolError::new(
                "ws_protocol_error",
                "Non-minimal 16-bit WebSocket length encoding.",
            ));
        }
        n
    } else {
        let mut ext = [0u8; 8];
        read_exact_until(reader, &mut ext, deadline, timeout_msg, set_timeout)?;
        let raw_len = u64::from_be_bytes(ext);
        if (raw_len & (1u64 << 63)) != 0 || raw_len <= 65_535 {
            return Err(PhontrolError::new(
                "ws_protocol_error",
                "Invalid or non-minimal 64-bit WebSocket length encoding.",
            ));
        }
        usize::try_from(raw_len).map_err(|_| {
            PhontrolError::new("ws_protocol_error", "WebSocket frame size overflow.")
        })?
    };

    if payload_len > MAX_CDP_BYTES {
        return Err(PhontrolError::new(
            "ws_frame_too_large",
            "WebSocket frame exceeded 16 MiB cap.",
        ));
    }

    let mut mask = [0u8; 4];
    if masked {
        read_exact_until(reader, &mut mask, deadline, timeout_msg, set_timeout)?;
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        read_exact_until(reader, &mut payload, deadline, timeout_msg, set_timeout)?;
    }
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Ok((fin, opcode, payload))
}

/// Convenience helper for reading a single client-masked frame (used in tests).
pub fn read_ws_frame<R: Read>(reader: &mut R) -> Result<(bool, u8, Vec<u8>)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    read_ws_frame_strict(reader, None, deadline, &mut |_| {})
}

fn extract_ws_path(ws_url: &str, expected_tab_id: Option<&str>) -> Result<String> {
    let Some(without_scheme) = ws_url.strip_prefix("ws://") else {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            format!("Unsupported Chrome DevTools WebSocket scheme (expected ws://): {ws_url:?}"),
        ));
    };
    let no_frag = without_scheme.split('#').next().unwrap_or(without_scheme);
    let Some(slash_idx) = no_frag.find('/') else {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            format!("Missing path in ws_url: {ws_url:?}"),
        ));
    };
    let path = &no_frag[slash_idx..];
    if !path.starts_with("/devtools/") || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            format!("Invalid DevTools WebSocket path: {path:?}"),
        ));
    }
    if let Some(tid) = expected_tab_id
        && !tid.is_empty()
        && !path.ends_with(&format!("/{tid}"))
    {
        return Err(PhontrolError::new(
            "cdp_protocol_error",
            format!("DevTools WebSocket path {path:?} does not match selected tab {tid:?}."),
        ));
    }
    Ok(path.to_string())
}

fn validate_ws_handshake_headers(hdr_text: &str, expected_accept: &str) -> Result<()> {
    let mut lines = hdr_text.lines();
    let status = lines.next().unwrap_or("");
    let status_parts: Vec<&str> = status.split_whitespace().collect();
    if status_parts.len() < 2 || !status_parts[0].starts_with("HTTP/1.") || status_parts[1] != "101"
    {
        return Err(PhontrolError::new(
            "ws_handshake_failed",
            format!("Expected HTTP 101 Switching Protocols, got {status:?}"),
        ));
    }
    let mut upgrade_ok = false;
    let mut conn_ok = false;
    let mut accept_val: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("upgrade") && val.eq_ignore_ascii_case("websocket") {
                upgrade_ok = true;
            } else if key.eq_ignore_ascii_case("connection")
                && val
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            {
                conn_ok = true;
            } else if key.eq_ignore_ascii_case("sec-websocket-accept") {
                accept_val = Some(val.to_string());
            }
        }
    }
    if !upgrade_ok || !conn_ok {
        return Err(PhontrolError::new(
            "ws_handshake_failed",
            "WebSocket 101 response missing required Upgrade/Connection headers.",
        ));
    }
    if accept_val.as_deref() != Some(expected_accept) {
        return Err(PhontrolError::new(
            "ws_handshake_failed",
            "WebSocket Sec-WebSocket-Accept mismatch.",
        ));
    }
    Ok(())
}

pub fn browser_eval(
    adb: &dyn AdbClient,
    serial: &str,
    expression: &str,
    tab_id: Option<&str>,
    socket_name: &str,
    timeout_sec: f64,
) -> Result<Value> {
    let t = validate_timeout_sec(timeout_sec)?;
    if expression.trim().is_empty() {
        return Err(PhontrolError::validation(
            "empty_expression",
            "JavaScript expression cannot be empty.",
        ));
    }
    // Single monotonic deadline across discovery, connect, handshake, and evaluation.
    let deadline = Instant::now() + Duration::from_secs_f64(t);

    let tabs_data = browser_list_tabs_until(adb, serial, socket_name, deadline)?;
    let tabs = tabs_data["tabs"].as_array().cloned().unwrap_or_default();
    if tabs.is_empty() {
        return Err(PhontrolError::device(
            "no_browser_tabs",
            "No open page tabs found in mobile Chrome.",
        ));
    }
    let chosen = if let Some(tid) = tab_id {
        tabs.iter()
            .find(|t| t["id"].as_str() == Some(tid))
            .ok_or_else(|| {
                PhontrolError::validation(
                    "tab_not_found",
                    format!("No Chrome tab with id {tid:?} found."),
                )
            })?
    } else {
        &tabs[0]
    };

    let ws_url = chosen["ws_url"].as_str().ok_or_else(|| {
        PhontrolError::device(
            "tab_ws_unavailable",
            "Selected Chrome tab has no webSocketDebuggerUrl (it may already be attached elsewhere).",
        )
    })?;
    let ws_path = extract_ws_path(ws_url, chosen["id"].as_str())?;

    let rem_conn = deadline
        .saturating_duration_since(Instant::now())
        .as_secs_f64();
    if rem_conn <= 0.0 {
        return Err(PhontrolError::timeout("CDP evaluation timed out.", None));
    }
    let mut stream = adb.connect_device_localabstract(serial, socket_name, rem_conn.min(15.0))?;
    let ws_key = base64::engine::general_purpose::STANDARD.encode(random_16_bytes());
    let expected_accept = compute_ws_accept(&ws_key);
    let upgrade_req = format!(
        "GET {ws_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    let rem_w = deadline.saturating_duration_since(Instant::now());
    if rem_w.is_zero() {
        return Err(PhontrolError::timeout(
            "WebSocket handshake timed out.",
            None,
        ));
    }
    let _ = stream.set_write_timeout(Some(rem_w));
    stream.write_all(upgrade_req.as_bytes()).map_err(|e| {
        if is_io_timeout(&e) {
            PhontrolError::timeout("WebSocket handshake write timed out.", None)
        } else {
            PhontrolError::new("ws_io_error", format!("WS handshake write failed: {e}"))
        }
    })?;

    // Read HTTP 101 handshake headers byte-by-byte so we never over-read WS frame bytes.
    let mut hdr_buf = Vec::with_capacity(512);
    let mut single = [0u8; 1];
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PhontrolError::timeout(
                "WebSocket handshake timed out.",
                None,
            ));
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read_exact(&mut single) {
            Ok(()) => {
                hdr_buf.push(single[0]);
                if hdr_buf.len() > 8192 {
                    return Err(PhontrolError::new(
                        "ws_protocol_error",
                        "WebSocket handshake headers exceeded 8 KiB.",
                    ));
                }
                if hdr_buf.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if is_io_timeout(&e) => {
                return Err(PhontrolError::timeout(
                    "WebSocket handshake timed out.",
                    None,
                ));
            }
            Err(e) => {
                return Err(PhontrolError::new(
                    "ws_io_error",
                    format!("WebSocket handshake read failed: {e}"),
                ));
            }
        }
    }
    let hdr_text = std::str::from_utf8(&hdr_buf).map_err(|_| {
        PhontrolError::new(
            "ws_protocol_error",
            "Non-UTF8 WebSocket handshake response.",
        )
    })?;
    validate_ws_handshake_headers(hdr_text, &expected_accept)?;

    let rem_eval_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(100) as u64;
    let cdp_cmd = json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
            "timeout": rem_eval_ms,
        }
    })
    .to_string();
    let rem_send = deadline.saturating_duration_since(Instant::now());
    if rem_send.is_zero() {
        return Err(PhontrolError::timeout(
            "CDP Runtime.evaluate timed out.",
            None,
        ));
    }
    let _ = stream.set_write_timeout(Some(rem_send));
    write_ws_client_frame(&mut stream, 0x1, cdp_cmd.as_bytes()).map_err(|e| {
        if is_io_timeout(&e) {
            PhontrolError::timeout("CDP send timed out.", None)
        } else {
            PhontrolError::new("ws_io_error", format!("CDP send failed: {e}"))
        }
    })?;

    let mut assembled = Vec::new();
    let mut in_text_msg = false;
    let mut read_clone = stream.try_clone().map_err(|e| {
        PhontrolError::new("ws_io_error", format!("Failed to clone WS stream: {e}"))
    })?;
    loop {
        let (fin, opcode, payload) =
            read_ws_frame_strict(&mut read_clone, Some(false), deadline, &mut |rem| {
                let _ = stream.set_read_timeout(Some(rem));
            })?;
        match opcode {
            0x8 => {
                return Err(PhontrolError::new(
                    "ws_closed",
                    "Chrome DevTools WebSocket closed before replying.",
                ));
            }
            0x9 => {
                let rem_p = deadline.saturating_duration_since(Instant::now());
                if rem_p.is_zero() {
                    return Err(PhontrolError::timeout("CDP pong timed out.", None));
                }
                let _ = stream.set_write_timeout(Some(rem_p));
                write_ws_client_frame(&mut stream, 0xA, &payload).map_err(|e| {
                    PhontrolError::new("ws_io_error", format!("WebSocket pong failed: {e}"))
                })?;
                continue;
            }
            0xA => continue,
            0x1 => {
                if in_text_msg {
                    return Err(PhontrolError::new(
                        "ws_protocol_error",
                        "Received new WebSocket text frame before previous fragmented message finished.",
                    ));
                }
                assembled.clear();
                assembled.extend_from_slice(&payload);
                in_text_msg = true;
            }
            0x0 => {
                if !in_text_msg {
                    return Err(PhontrolError::new(
                        "ws_protocol_error",
                        "Received unexpected WebSocket continuation frame.",
                    ));
                }
                if assembled.len().saturating_add(payload.len()) > MAX_CDP_BYTES {
                    return Err(PhontrolError::new(
                        "ws_frame_too_large",
                        "Assembled WebSocket message exceeded 16 MiB.",
                    ));
                }
                assembled.extend_from_slice(&payload);
            }
            0x2 => {
                return Err(PhontrolError::new(
                    "ws_protocol_error",
                    "Received unexpected binary WebSocket frame from CDP.",
                ));
            }
            _ => continue,
        }
        if fin && in_text_msg {
            in_text_msg = false;
            let text_msg = std::str::from_utf8(&assembled).map_err(|_| {
                PhontrolError::new(
                    "ws_protocol_error",
                    "Invalid UTF-8 in WebSocket text frame.",
                )
            })?;
            let msg: Value = serde_json::from_str(text_msg).map_err(|e| {
                PhontrolError::new(
                    "cdp_protocol_error",
                    format!("Invalid CDP JSON message: {e}"),
                )
            })?;
            if msg.get("id").and_then(Value::as_i64) == Some(1) {
                let _ = write_ws_client_frame(&mut stream, 0x8, &[]);
                if let Some(err) = msg.get("error") {
                    return Err(PhontrolError::new(
                        "cdp_eval_error",
                        format!("CDP error: {err}"),
                    ));
                }
                let Some(result_obj) = msg.get("result").and_then(Value::as_object) else {
                    return Err(PhontrolError::new(
                        "cdp_protocol_error",
                        "CDP response missing `result` object.",
                    ));
                };
                if let Some(exc) = result_obj.get("exceptionDetails") {
                    return Err(PhontrolError::new(
                        "js_exception",
                        format!(
                            "JavaScript exception: {}",
                            exc["text"].as_str().unwrap_or("evaluation failed")
                        ),
                    ));
                }
                let Some(remote_obj) = result_obj.get("result").and_then(Value::as_object) else {
                    return Err(PhontrolError::new(
                        "cdp_protocol_error",
                        "CDP Runtime.evaluate response missing `result.result`.",
                    ));
                };
                let val_type = remote_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        PhontrolError::new("cdp_protocol_error", "CDP RemoteObject missing `type`.")
                    })?;
                let val = if let Some(v) = remote_obj.get("value") {
                    v.clone()
                } else if let Some(unser) = remote_obj.get("unserializableValue") {
                    unser.clone()
                } else {
                    Value::Null
                };
                return Ok(json!({
                    "tab_id": chosen["id"],
                    "title": chosen["title"],
                    "url": chosen["url"],
                    "type": val_type,
                    "value": val,
                }));
            }
        }
    }
}

pub fn browser_extract(
    adb: &dyn AdbClient,
    serial: &str,
    mode: &str,
    tab_id: Option<&str>,
    socket_name: &str,
    max_chars: usize,
    timeout_sec: f64,
) -> Result<Value> {
    let limit = if max_chars == 0 {
        500_000
    } else {
        max_chars.min(500_000)
    };
    // Slice inside the browser JS so full pages never cross the wire or leak into JSON/MCP `value`.
    let expr = match mode {
        "text" => format!(
            "(() => {{ const s = (document.body && document.body.innerText) ? document.body.innerText : ''; return {{ title: document.title || '', url: location.href || '', content: s.slice(0, {limit}), total_chars: s.length, truncated: s.length > {limit} }}; }})()"
        ),
        "html" => format!(
            "(() => {{ const s = document.documentElement ? document.documentElement.outerHTML : ''; return {{ title: document.title || '', url: location.href || '', content: s.slice(0, {limit}), total_chars: s.length, truncated: s.length > {limit} }}; }})()"
        ),
        other => {
            return Err(PhontrolError::validation(
                "invalid_mode",
                format!("Invalid browser extract mode {other:?}."),
            ));
        }
    };
    let res = browser_eval(adb, serial, &expr, tab_id, socket_name, timeout_sec)?;
    let obj = &res["value"];
    Ok(json!({
        "tab_id": res["tab_id"],
        "title": obj.get("title").cloned().unwrap_or_else(|| res["title"].clone()),
        "url": obj.get("url").cloned().unwrap_or_else(|| res["url"].clone()),
        "content": obj.get("content").and_then(Value::as_str).unwrap_or(""),
        "total_chars": obj.get("total_chars").and_then(Value::as_u64).unwrap_or(0),
        "truncated": obj.get("truncated").and_then(Value::as_bool).unwrap_or(false),
    }))
}

fn is_allowed_loopback_host(host: &str, port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == format!("127.0.0.1:{port}")
        || h == format!("localhost:{port}")
        || h == format!("[::1]:{port}")
}

fn is_allowed_loopback_origin(origin: &str, port: u16) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    let Some(rest) = o.strip_prefix("http://") else {
        return false;
    };
    is_allowed_loopback_host(rest, port)
}

/// Read and validate the initial HTTP request headers on a CDP bridge client connection
/// before opening/forwarding to the device DevTools socket (blocks DNS rebinding & cross-origin WS).
fn read_and_validate_bridge_handshake(
    stream: &mut TcpStream,
    port: u16,
) -> std::result::Result<Vec<u8>, &'static str> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let mut scan_from = 0usize;
    let header_end = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("408 Request Timeout");
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read(&mut chunk) {
            Ok(0) => return Err("400 Bad Request"),
            Ok(n) => {
                if buf.len() + n > 8192 {
                    return Err("431 Request Header Fields Too Large");
                }
                buf.extend_from_slice(&chunk[..n]);
                let start = scan_from.saturating_sub(3);
                if let Some(rel) = buf[start..].windows(4).position(|w| w == b"\r\n\r\n") {
                    break start + rel;
                }
                scan_from = buf.len();
            }
            Err(e) if is_io_timeout(&e) => return Err("408 Request Timeout"),
            Err(_) => return Err("400 Bad Request"),
        }
    };

    let Ok(hdr_str) = std::str::from_utf8(&buf[..header_end]) else {
        return Err("400 Bad Request");
    };
    let mut host = String::new();
    let mut origin = String::new();
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("host") {
                if !host.is_empty() {
                    return Err("400 Bad Request");
                }
                host = v.trim().to_string();
            } else if k.trim().eq_ignore_ascii_case("origin") {
                origin = v.trim().to_string();
            }
        }
    }
    if !is_allowed_loopback_host(&host, port) {
        return Err("403 Forbidden");
    }
    if !origin.is_empty() && !is_allowed_loopback_origin(&origin, port) {
        return Err("403 Forbidden");
    }
    Ok(buf)
}

/// Loopback-only (`127.0.0.1`) TCP bridge exposing Android Chrome's CDP socket to local tools
/// (Playwright, Puppeteer, agent-browser, chrome://inspect) over USB/ADB.
pub fn run_browser_cdp_bridge<A: AdbClient + Clone + Send + Sync + 'static>(
    adb: A,
    serial: String,
    port: u16,
    socket_name: String,
    duration_sec: Option<f64>,
) -> Result<Value> {
    validate_socket_name(&socket_name)?;
    if let Some(d) = duration_sec
        && (!d.is_finite() || d <= 0.0 || d > 86_400.0)
    {
        return Err(PhontrolError::validation(
            "invalid_duration",
            "--duration must be in (0, 86400].",
        ));
    }
    let probe = adb.connect_device_localabstract(&serial, &socket_name, 5.0)?;
    drop(probe);

    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        PhontrolError::new(
            "bind_failed",
            format!("Failed to bind CDP bridge on 127.0.0.1:{port}: {e}"),
        )
    })?;
    run_cdp_bridge_on_listener(adb, serial, socket_name, duration_sec, listener, None)
}

pub fn run_cdp_bridge_on_listener<A: AdbClient + Clone + Send + Sync + 'static>(
    adb: A,
    serial: String,
    socket_name: String,
    duration_sec: Option<f64>,
    listener: TcpListener,
    ready_tx: Option<std::sync::mpsc::Sender<u16>>,
) -> Result<Value> {
    validate_socket_name(&socket_name)?;
    let local_addr = listener.local_addr().map_err(|e| {
        PhontrolError::new("bind_failed", format!("Failed to read listener addr: {e}"))
    })?;
    if !local_addr.ip().is_loopback() {
        return Err(PhontrolError::validation(
            "non_loopback_cdp_forbidden",
            format!("CDP bridge listener must be bound to loopback, got {local_addr}."),
        ));
    }
    let actual_port = local_addr.port();
    let _ = listener.set_nonblocking(true);
    let url = format!("http://127.0.0.1:{actual_port}");
    eprintln!(
        "phontrol browser cdp bridge listening on {url} -> {serial}:{socket_name} (loopback only)"
    );
    if let Some(tx) = ready_tx {
        let _ = tx.send(actual_port);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(0));
    let mut handled = 0u64;
    let started = Instant::now();
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();

    loop {
        if let Some(dur) = duration_sec
            && started.elapsed().as_secs_f64() >= dur
        {
            break;
        }
        workers.retain(|h| !h.is_finished());
        match listener.accept() {
            Ok((mut client_stream, _)) => {
                let _ = client_stream.set_nonblocking(false);
                let prev = active.fetch_add(1, Ordering::AcqRel);
                if prev >= MAX_BRIDGE_CONNS {
                    active.fetch_sub(1, Ordering::AcqRel);
                    let _ = client_stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                handled += 1;
                let adb_c = adb.clone();
                let ser_c = serial.clone();
                let sock_c = socket_name.clone();
                let active_c = active.clone();
                let stop_c = stop.clone();
                workers.push(thread::spawn(move || {
                    struct Dec(Arc<AtomicUsize>);
                    impl Drop for Dec {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    let _dec = Dec(active_c);
                    let _ = client_stream.set_write_timeout(Some(Duration::from_secs(5)));

                    let initial_bytes =
                        match read_and_validate_bridge_handshake(&mut client_stream, actual_port) {
                            Ok(b) => b,
                            Err(status) => {
                                let resp = format!(
                                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = client_stream.write_all(resp.as_bytes());
                                return;
                            }
                        };

                    let Ok(mut dev_stream) =
                        adb_c.connect_device_localabstract(&ser_c, &sock_c, 5.0)
                    else {
                        let _ = client_stream.write_all(
                            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    };
                    let _ = dev_stream.set_write_timeout(Some(Duration::from_secs(5)));
                    if dev_stream.write_all(&initial_bytes).is_err() {
                        return;
                    }

                    let (Ok(mut c_read), Ok(mut c_write)) =
                        (client_stream.try_clone(), client_stream.try_clone())
                    else {
                        return;
                    };
                    let (Ok(mut d_read), Ok(mut d_write)) =
                        (dev_stream.try_clone(), dev_stream.try_clone())
                    else {
                        return;
                    };
                    let _ = c_read.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = d_read.set_read_timeout(Some(Duration::from_millis(200)));

                    let conn_done = Arc::new(AtomicBool::new(false));
                    let done_a = conn_done.clone();
                    let stop_a = stop_c.clone();
                    let t1 = thread::spawn(move || {
                        let mut buf = [0u8; 8192];
                        let mut last_activity = Instant::now();
                        while !stop_a.load(Ordering::Relaxed) && !done_a.load(Ordering::Relaxed) {
                            if last_activity.elapsed().as_secs_f64() > BRIDGE_IDLE_SECS {
                                break;
                            }
                            match c_read.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    last_activity = Instant::now();
                                    if d_write.write_all(&buf[..n]).is_err() {
                                        break;
                                    }
                                }
                                Err(e) if is_io_timeout(&e) => continue,
                                Err(_) => break,
                            }
                        }
                        done_a.store(true, Ordering::Relaxed);
                        let _ = d_write.shutdown(Shutdown::Both);
                    });

                    let mut buf = [0u8; 8192];
                    let mut last_activity = Instant::now();
                    while !stop_c.load(Ordering::Relaxed) && !conn_done.load(Ordering::Relaxed) {
                        if last_activity.elapsed().as_secs_f64() > BRIDGE_IDLE_SECS {
                            break;
                        }
                        match d_read.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                last_activity = Instant::now();
                                if c_write.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            Err(e) if is_io_timeout(&e) => continue,
                            Err(_) => break,
                        }
                    }
                    conn_done.store(true, Ordering::Relaxed);
                    let _ = c_write.shutdown(Shutdown::Both);
                    let _ = d_read.shutdown(Shutdown::Both);
                    let _ = t1.join();
                }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    for h in workers {
        let _ = h.join();
    }
    Ok(json!({
        "url": url,
        "port": actual_port,
        "socket": socket_name,
        "connections_handled": handled,
        "elapsed_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
    }))
}

pub fn tunnel_add(
    adb: &dyn AdbClient,
    serial: &str,
    device_port: u16,
    host_port: u16,
    rebind: bool,
    allow_wildcard: bool,
) -> Result<Value> {
    if device_port == 0 || host_port == 0 {
        return Err(PhontrolError::validation(
            "invalid_port",
            "Device and host ports must be in 1..=65535.",
        ));
    }
    if !allow_wildcard {
        return Err(PhontrolError::validation(
            "wildcard_exposure_confirmation_required",
            "Note: Android `adb reverse tcp:<port>` can bind `0.0.0.0:<port>` on the phone's network interfaces, exposing the ADB server host's local service to peers reachable from the phone. Pass `--allow-wildcard` to acknowledge and create this reverse tunnel.",
        ));
    }
    let remote = format!("tcp:{device_port}");
    let local = format!("tcp:{host_port}");
    let args: Vec<&str> = if rebind {
        vec!["reverse", &remote, &local]
    } else {
        vec!["reverse", "--no-rebind", &remote, &local]
    };
    adb.run(&args, Some(serial), 10.0, true)?;
    let ep = adb.endpoint();
    Ok(json!({
        "device_port": device_port,
        "host_port": host_port,
        "remote": remote,
        "local": local,
        "rebind": rebind,
        "adb_server_host": ep.host,
        "warning": "Device-side adbd may bind 0.0.0.0:<device_port> across phone interfaces until removed with `phontrol tunnel remove`.",
        "hint": format!("Phone apps/Chrome can now reach {}:{} at http://127.0.0.1:{device_port}", ep.host, host_port),
    }))
}

pub fn tunnel_list(adb: &dyn AdbClient, serial: &str) -> Result<Value> {
    let out = adb.run(&["reverse", "--list"], Some(serial), 10.0, true)?;
    let mut tunnels = Vec::new();
    for line in out.stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 {
            tunnels.push(json!({
                "transport": parts[0],
                "remote": parts[1],
                "local": parts[2],
            }));
        }
    }
    Ok(json!({ "count": tunnels.len(), "tunnels": tunnels }))
}

pub fn tunnel_remove(adb: &dyn AdbClient, serial: &str, device_port: u16) -> Result<Value> {
    if device_port == 0 {
        return Err(PhontrolError::validation(
            "invalid_port",
            "Device port must be in 1..=65535.",
        ));
    }
    let remote = format!("tcp:{device_port}");
    adb.run(&["reverse", "--remove", &remote], Some(serial), 10.0, true)?;
    Ok(json!({ "removed": remote }))
}

pub fn tunnel_clear(adb: &dyn AdbClient, serial: &str) -> Result<Value> {
    adb.run(&["reverse", "--remove-all"], Some(serial), 10.0, true)?;
    Ok(json!({ "cleared": true }))
}
