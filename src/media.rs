use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, imageops::FilterType};
use regex::Regex;
use serde_json::{Value, json};

use crate::adb::{AdbClient, quote_shell_arg, quote_shell_args, validate_device_path};
use crate::errors::{PhontrolError, Result};
use crate::screen::Element;
use crate::state::{DeviceStateStore, unix_secs_f64};
use crate::vision::{draw_annotations, draw_grid_overlay, parse_crop_rect};

pub const GALLERY_DIR: &str = "/sdcard/DCIM/Phontrol";
pub const RECORD_REMOTE_DIR: &str = "/sdcard/Download";
pub const MAX_RECORD_SECONDS: u32 = 180;

#[derive(Debug, Clone)]
pub struct ShotResult {
    pub path: PathBuf,
    pub device_width: u32,
    pub device_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub scale: f64,
    pub is_blank_frame: bool,
    pub raw: bool,
    pub crop_box: Option<(u32, u32, u32, u32)>,
    pub grid: bool,
    pub annotations: Option<Vec<Value>>,
}

impl ShotResult {
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("path".into(), json!(self.path.to_string_lossy()));
        obj.insert(
            "device_size".into(),
            json!([self.device_width, self.device_height]),
        );
        obj.insert(
            "image_size".into(),
            json!([self.image_width, self.image_height]),
        );
        obj.insert(
            "scale".into(),
            json!((self.scale * 10000.0).round() / 10000.0),
        );
        obj.insert("is_blank_frame".into(), json!(self.is_blank_frame));
        obj.insert("raw".into(), json!(self.raw));
        if let Some((x, y, w, h)) = self.crop_box {
            obj.insert("crop_box".into(), json!([x, y, x + w, y + h]));
        }
        if self.grid {
            obj.insert("grid".into(), json!(true));
        }
        if let Some(ref anns) = self.annotations {
            obj.insert("annotations".into(), json!(anns));
            obj.insert("annotation_count".into(), json!(anns.len()));
        }
        Value::Object(obj)
    }
}

pub fn is_blank_image(img: &DynamicImage) -> bool {
    let gray = img.to_luma8();
    let raw = gray.as_raw();
    if raw.is_empty() {
        return true;
    }
    let n = raw.len() as f64;
    let sum: f64 = raw.iter().map(|&p| p as f64).sum();
    let mean = sum / n;
    if mean > 1.0 {
        return false;
    }
    let var: f64 = raw.iter().map(|&p| (p as f64 - mean).powi(2)).sum::<f64>() / n;
    var.sqrt() <= 0.75
}

pub fn frame_mean_diff(img_a: &DynamicImage, img_b: &DynamicImage) -> f64 {
    if img_a.width() != img_b.width() || img_a.height() != img_b.height() {
        return 255.0;
    }
    let a = img_a.to_rgb8();
    let b = img_b.to_rgb8();
    let ra = a.as_raw();
    let rb = b.as_raw();
    if ra.is_empty() {
        return 0.0;
    }
    let sum: u64 = ra
        .iter()
        .zip(rb.iter())
        .map(|(&x, &y)| x.abs_diff(y) as u64)
        .sum();
    sum as f64 / ra.len() as f64
}

pub fn capture_png_bytes(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> Result<Vec<u8>> {
    let raw = adb.run_bytes(&["exec-out", "screencap", "-p"], Some(serial), timeout_sec)?;
    if raw.len() < 24 || !raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(PhontrolError::new(
            "capture_failed",
            "screencap returned empty or invalid PNG bytes.",
        ));
    }
    Ok(raw)
}

pub fn capture_pil_image(
    adb: &dyn AdbClient,
    serial: &str,
    timeout_sec: f64,
) -> Result<(DynamicImage, Vec<u8>)> {
    let raw = capture_png_bytes(adb, serial, timeout_sec)?;
    let img = image::load_from_memory_with_format(&raw, ImageFormat::Png).map_err(|e| {
        PhontrolError::new(
            "capture_failed",
            format!("Failed to decode screencap PNG: {e}"),
        )
    })?;
    Ok((img, raw))
}

#[allow(clippy::too_many_arguments)]
pub fn take_screenshot(
    adb: &dyn AdbClient,
    serial: &str,
    out_path: &Path,
    max_dim: u32,
    quality: u8,
    raw: bool,
    timeout_sec: f64,
    crop: Option<&str>,
    grid: bool,
    grid_step: u32,
    annotate_elements: Option<&[Element]>,
) -> Result<ShotResult> {
    if raw && (crop.is_some() || grid || annotate_elements.is_some()) {
        return Err(PhontrolError::validation(
            "raw_incompatible",
            "--raw saves unmodified PNG bytes and cannot be combined with --crop, --grid, or --annotate.",
        ));
    }
    if !(1..=95).contains(&quality) {
        return Err(PhontrolError::validation(
            "invalid_quality",
            "--quality must be in 1..95.",
        ));
    }

    let (img, png_bytes) = capture_pil_image(adb, serial, timeout_sec)?;
    let (dev_w, dev_h) = (img.width(), img.height());
    let blank = is_blank_image(&img);
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to create dir: {e}")))?;
    }

    if raw {
        fs::write(out_path, &png_bytes).map_err(|e| {
            PhontrolError::new("io_error", format!("Failed to write screenshot: {e}"))
        })?;
        return Ok(ShotResult {
            path: out_path.to_path_buf(),
            device_width: dev_w,
            device_height: dev_h,
            image_width: dev_w,
            image_height: dev_h,
            scale: 1.0,
            is_blank_frame: blank,
            raw: true,
            crop_box: None,
            grid: false,
            annotations: None,
        });
    }

    let (crop_box, origin, work_img) = if let Some(spec) = crop {
        let (x, y, w, h) = parse_crop_rect(spec, dev_w, dev_h)?;
        (Some((x, y, w, h)), (x, y), img.crop_imm(x, y, w, h))
    } else {
        (None, (0, 0), img)
    };

    let (src_w, src_h) = (work_img.width(), work_img.height());
    let (scale, mut out_img) = if max_dim > 0 && src_w.max(src_h) > max_dim {
        let sc = max_dim as f64 / src_w.max(src_h) as f64;
        let nw = ((src_w as f64 * sc).round() as u32).max(1);
        let nh = ((src_h as f64 * sc).round() as u32).max(1);
        (sc, work_img.resize_exact(nw, nh, FilterType::Lanczos3))
    } else {
        (1.0, work_img)
    };

    if grid {
        out_img = draw_grid_overlay(&out_img, grid_step, scale, origin)?;
    }
    let annotations = if let Some(elems) = annotate_elements {
        let (annotated, list) = draw_annotations(&out_img, elems, scale, origin);
        out_img = annotated;
        Some(list)
    } else {
        None
    };

    let ext = out_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    if ext == "jpg" || ext == "jpeg" {
        let rgb = out_img.to_rgb8();
        let fh = File::create(out_path)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to create JPEG: {e}")))?;
        let mut enc = JpegEncoder::new_with_quality(fh, quality);
        enc.encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| PhontrolError::new("io_error", format!("Failed to encode JPEG: {e}")))?;
    } else {
        out_img
            .save_with_format(out_path, ImageFormat::Png)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to save PNG: {e}")))?;
    }

    Ok(ShotResult {
        path: out_path.to_path_buf(),
        device_width: dev_w,
        device_height: dev_h,
        image_width: out_img.width(),
        image_height: out_img.height(),
        scale,
        is_blank_frame: blank,
        raw: false,
        crop_box,
        grid,
        annotations,
    })
}

// --- MediaStore Push ---

pub fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "txt" => "text/plain",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn mediastore_collection(local_path: &Path) -> (&'static str, &'static str) {
    let mime = guess_mime(local_path);
    if mime.starts_with("image/") {
        ("content://media/external/images/media", mime)
    } else if mime.starts_with("video/") {
        ("content://media/external/video/media", mime)
    } else if mime.starts_with("audio/") {
        ("content://media/external/audio/media", mime)
    } else {
        ("content://media/external/file", mime)
    }
}

fn current_android_user(adb: &dyn AdbClient, serial: &str) -> String {
    let out = adb
        .shell_args(serial, &["am", "get-current-user"], 5.0, false)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !out.is_empty() && out.bytes().all(|b| b.is_ascii_digit()) {
        out
    } else {
        "0".to_string()
    }
}

fn canonical_storage_variants(remote_path: &str, user: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    set.insert(remote_path.to_string());
    let emu_prefix = format!("/storage/emulated/{user}/");
    if let Some(rest) = remote_path.strip_prefix("/sdcard/") {
        set.insert(format!("{emu_prefix}{rest}"));
        set.insert(format!("/storage/emulated/0/{rest}"));
    } else if let Some(rest) = remote_path.strip_prefix(&emu_prefix) {
        set.insert(format!("/sdcard/{rest}"));
    } else if let Some(rest) = remote_path.strip_prefix("/storage/emulated/0/") {
        set.insert(format!("/sdcard/{rest}"));
    }
    set
}

pub fn parse_mediastore_row(line: &str) -> Option<(String, String, Option<u64>, Option<u64>)> {
    static ROW_RE: OnceLock<Regex> = OnceLock::new();
    let re = ROW_RE.get_or_init(|| {
        Regex::new(r"_id=(\d+),\s*_data=(.*),\s*_size=([^,\s]+),\s*date_modified=([^\s,]+)\s*$")
            .unwrap()
    });
    let cap = re.captures(line)?;
    let row_id = cap[1].to_string();
    let row_path = cap[2].trim().to_string();
    let row_size = cap[3].trim().parse::<u64>().ok();
    let row_mtime = cap[4].trim().parse::<u64>().ok();
    Some((row_id, row_path, row_size, row_mtime))
}

fn query_mediastore_row(
    adb: &dyn AdbClient,
    serial: &str,
    user: &str,
    collection_uri: &str,
    remote_path: &str,
) -> Option<(String, String, Option<u64>, Option<u64>)> {
    let variants = canonical_storage_variants(remote_path, user);
    let mut args = vec!["content", "query"];
    if user != "0" {
        args.push("--user");
        args.push(user);
    }
    args.extend_from_slice(&[
        "--uri",
        collection_uri,
        "--projection",
        "_id:_data:_size:date_modified",
        "--sort",
        "_id DESC",
    ]);
    let out = adb
        .shell_args(serial, &args, 8.0, false)
        .unwrap_or_default();
    for line in out.lines() {
        if let Some(parsed) = parse_mediastore_row(line)
            && variants.contains(&parsed.1)
        {
            return Some(parsed);
        }
    }
    None
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn push_media(
    adb: &dyn AdbClient,
    serial: &str,
    local_path: &Path,
    remote_path: Option<&str>,
    gallery: bool,
    overwrite: bool,
    index_timeout: f64,
) -> Result<Value> {
    if !local_path.is_file() {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("Local file not found: {}", local_path.display()),
        ));
    }
    let target = if gallery {
        match remote_path {
            Some(r) => r.to_string(),
            None => format!(
                "{GALLERY_DIR}/{}",
                local_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
            ),
        }
    } else {
        remote_path
            .ok_or_else(|| {
                PhontrolError::validation(
                    "missing_remote",
                    "Remote path is required unless --gallery is set.",
                )
            })?
            .to_string()
    };
    validate_device_path(&target)?;

    if gallery && !overwrite {
        let chk = format!(
            "test -e {} && echo YES || echo NO",
            quote_shell_arg(&target)
        );
        if adb.shell_raw(serial, &chk, 6.0, false)?.stdout.trim() == "YES" {
            return Err(PhontrolError::validation(
                "file_exists",
                format!("Remote file already exists: {target}. Pass --overwrite to replace it."),
            ));
        }
    }

    let (collection_uri, mime) = mediastore_collection(local_path);
    let android_user = if gallery {
        current_android_user(adb, serial)
    } else {
        "0".to_string()
    };
    let mut pre_push_sec: Option<u64> = None;
    let mut stale_sig: Option<(String, Option<u64>, Option<u64>)> = None;
    if gallery && overwrite {
        let ts_raw = adb
            .shell_args(serial, &["date", "+%s"], 5.0, true)?
            .trim()
            .to_string();
        let Ok(ts) = ts_raw.parse::<u64>() else {
            return Err(PhontrolError::new(
                "device_clock_unavailable",
                format!(
                    "Could not read device epoch timestamp before gallery overwrite (got {ts_raw:?})."
                ),
            ));
        };
        let mut min_sec = ts;
        if let Some(existing) =
            query_mediastore_row(adb, serial, &android_user, collection_uri, &target)
        {
            stale_sig = Some((existing.0.clone(), existing.2, existing.3));
            if let Some(em) = existing.3
                && min_sec <= em
            {
                thread::sleep(Duration::from_millis(1050));
                min_sec = em + 1;
            }
        }
        pre_push_sec = Some(min_sec);
    }

    let local_size = fs::metadata(local_path)
        .map_err(|e| PhontrolError::new("io_error", format!("stat failed: {e}")))?
        .len();
    adb.push_file(serial, local_path, &target, 60.0)?;
    if gallery && overwrite {
        // `adb push` preserves host file mtime; touch updates device mtime for MediaStore freshness.
        let _ = adb.shell_args(serial, &["touch", &target], 6.0, false);
    }

    if !gallery {
        return Ok(json!({
            "local_path": local_path.to_string_lossy(),
            "remote_path": target,
            "bytes": local_size,
            "gallery": false,
        }));
    }

    let file_uri = format!("file://{}", percent_encode_path(&target));
    let _ = adb.shell_args(
        serial,
        &[
            "am",
            "broadcast",
            "-a",
            "android.intent.action.MEDIA_SCANNER_SCAN_FILE",
            "-d",
            &file_uri,
        ],
        8.0,
        false,
    );

    let deadline = Instant::now() + Duration::from_secs_f64(index_timeout.max(0.5));
    let mut media_uri: Option<String> = None;
    while Instant::now() < deadline {
        if let Some((row_id, _, row_size, row_mtime)) =
            query_mediastore_row(adb, serial, &android_user, collection_uri, &target)
        {
            let size_ok = row_size == Some(local_size);
            let mtime_ok = match pre_push_sec {
                Some(min_m) => row_mtime.map(|m| m >= min_m).unwrap_or(false),
                None => true,
            };
            let not_stale = match &stale_sig {
                Some(sig) => &(row_id.clone(), row_size, row_mtime) != sig,
                None => true,
            };
            if size_ok && mtime_ok && not_stale {
                media_uri = Some(format!("{collection_uri}/{row_id}"));
                break;
            }
        }
        thread::sleep(Duration::from_millis(250));
    }

    let Some(uri) = media_uri else {
        return Err(PhontrolError::new(
            "mediastore_index_timeout",
            format!("Pushed {target}, but MediaStore did not index it within {index_timeout:.1}s."),
        ));
    };

    Ok(json!({
        "local_path": local_path.to_string_lossy(),
        "remote_path": target,
        "bytes": local_size,
        "gallery": true,
        "mime": mime,
        "media_uri": uri,
    }))
}

// --- Strict ISO BMFF MP4 Validation & Durable Screen Recording ---

fn is_printable_fourcc(b: &[u8]) -> bool {
    b.len() == 4 && b.iter().all(|&c| (0x20..=0x7E).contains(&c))
}

fn moov_has_valid_children(fh: &mut File, start: u64, end: u64) -> bool {
    let mut pos = start;
    let mut seen_meta = false;
    let mut count = 0usize;
    while pos + 8 <= end {
        if fh.seek(SeekFrom::Start(pos)).is_err() {
            return false;
        }
        let mut hdr = [0u8; 8];
        if fh.read_exact(&mut hdr).is_err() {
            return false;
        }
        let mut csize = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let ctype = &hdr[4..8];
        if !is_printable_fourcc(ctype) {
            return false;
        }
        let mut hlen = 8u64;
        if csize == 1 {
            let mut ext = [0u8; 8];
            if fh.read_exact(&mut ext).is_err() {
                return false;
            }
            csize = u64::from_be_bytes(ext);
            hlen = 16;
        } else if csize == 0 {
            csize = end - pos;
        }
        let Some(next_pos) = pos.checked_add(csize) else {
            return false;
        };
        if csize < hlen || next_pos > end {
            return false;
        }
        if ctype == b"mvhd" || ctype == b"trak" {
            seen_meta = true;
        }
        pos = next_pos;
        count += 1;
        if count > 512 {
            return false;
        }
    }
    pos == end && seen_meta
}

pub fn has_valid_mp4_boxes(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let file_size = meta.len();
    if file_size < 32 {
        return false;
    }
    let Ok(mut fh) = File::open(path) else {
        return false;
    };
    let mut offset = 0u64;
    let mut box_idx = 0usize;
    let (mut seen_ftyp, mut seen_moov, mut seen_mdat) = (false, false, false);
    while offset + 8 <= file_size {
        if fh.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut hdr = [0u8; 8];
        if fh.read_exact(&mut hdr).is_err() {
            return false;
        }
        let mut box_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = &hdr[4..8];
        if !is_printable_fourcc(box_type) {
            return false;
        }
        let mut hlen = 8u64;
        if box_size == 1 {
            let mut ext = [0u8; 8];
            if fh.read_exact(&mut ext).is_err() {
                return false;
            }
            box_size = u64::from_be_bytes(ext);
            hlen = 16;
        } else if box_size == 0 {
            box_size = file_size - offset;
        }
        let Some(next_offset) = offset.checked_add(box_size) else {
            return false;
        };
        if box_size < hlen || next_offset > file_size {
            return false;
        }
        if box_idx == 0 && box_type != b"ftyp" {
            return false;
        }
        if box_type == b"ftyp" {
            if box_size - hlen < 8 {
                return false;
            }
            let mut brand = [0u8; 4];
            if fh.read_exact(&mut brand).is_err() || !is_printable_fourcc(&brand) {
                return false;
            }
            seen_ftyp = true;
        } else if box_type == b"moov" {
            if !moov_has_valid_children(&mut fh, offset + hlen, next_offset) {
                return false;
            }
            seen_moov = true;
        } else if box_type == b"mdat" && box_size - hlen > 0 {
            seen_mdat = true;
        }
        offset = next_offset;
        box_idx += 1;
        if box_idx > 1024 {
            return false;
        }
    }
    offset == file_size && seen_ftyp && seen_moov && seen_mdat
}

fn is_recorder_pid_alive(
    adb: &dyn AdbClient,
    serial: &str,
    pid: u32,
    remote_path: &str,
) -> Result<bool> {
    let cmd = format!(
        "test -r /proc/{pid}/cmdline && grep -aq -- screenrecord /proc/{pid}/cmdline && grep -aq -- {} /proc/{pid}/cmdline && echo ALIVE || echo DEAD",
        quote_shell_arg(remote_path)
    );
    let out = adb.shell_raw(serial, &cmd, 6.0, false)?;
    Ok(out.stdout.trim() == "ALIVE")
}

fn remote_file_exists(adb: &dyn AdbClient, serial: &str, remote_path: &str) -> Result<bool> {
    let cmd = format!(
        "test -s {} && echo YES || echo NO",
        quote_shell_arg(remote_path)
    );
    let out = adb.shell_raw(serial, &cmd, 6.0, false)?;
    Ok(out.stdout.trim() == "YES")
}

pub fn record_status(adb: &dyn AdbClient, serial: &str, store: &DeviceStateStore) -> Value {
    let Some(mut rec) = store.load_record() else {
        return json!({ "status": "idle" });
    };
    let pid = rec.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let remote_path = rec
        .get("remote_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let status = rec
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let started_at = rec
        .get("started_at")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_secs_f64);
    let elapsed = ((unix_secs_f64() - started_at).max(0.0) * 100.0).round() / 100.0;

    if let Some(obj) = rec.as_object_mut() {
        obj.insert("elapsed_sec".into(), json!(elapsed));
        if status == "committed_local" {
            return rec;
        }
        let alive_res = if pid > 0 && !remote_path.is_empty() {
            is_recorder_pid_alive(adb, serial, pid, &remote_path)
        } else {
            Ok(false)
        };
        let exists_res = if !remote_path.is_empty() {
            remote_file_exists(adb, serial, &remote_path)
        } else {
            Ok(false)
        };
        match (alive_res, exists_res) {
            (Ok(true), _) => {
                obj.insert("status".into(), json!("running"));
            }
            (Ok(false), Ok(true)) => {
                obj.insert("status".into(), json!("exited_unpulled"));
            }
            (Ok(false), Ok(false)) => {
                obj.insert("status".into(), json!("stale_or_failed"));
            }
            (Err(_), _) | (_, Err(_)) => {
                // Transient ADB error: never misclassify as stale or clear the recovery journal.
                obj.insert("status".into(), json!("unknown_transport_error"));
            }
        }
    }
    rec
}

#[allow(clippy::too_many_arguments)]
pub fn record_start(
    adb: &dyn AdbClient,
    serial: &str,
    store: &DeviceStateStore,
    local_out: &Path,
    time_limit: u32,
    bit_rate: u32,
    size: Option<&str>,
    overwrite: bool,
) -> Result<Value> {
    if !(1..=MAX_RECORD_SECONDS).contains(&time_limit) {
        return Err(PhontrolError::validation(
            "invalid_time_limit",
            format!("--time-limit must be between 1 and {MAX_RECORD_SECONDS} seconds."),
        ));
    }
    if let Some(s) = size {
        static SIZE_RE: OnceLock<Regex> = OnceLock::new();
        let re = SIZE_RE.get_or_init(|| Regex::new(r"^\d+x\d+$").unwrap());
        if !re.is_match(s) {
            return Err(PhontrolError::validation(
                "invalid_size",
                format!("Invalid recording --size {s:?}; expected WxH."),
            ));
        }
    }
    if local_out.exists() && !overwrite {
        return Err(PhontrolError::validation(
            "file_exists",
            format!(
                "Local output file already exists: {}. Pass --overwrite to replace it.",
                local_out.display()
            ),
        ));
    }

    let existing = record_status(adb, serial, store);
    let est = existing
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    if matches!(
        est,
        "running" | "exited_unpulled" | "starting" | "unknown_transport_error"
    ) {
        return Err(PhontrolError::new(
            "record_active",
            format!(
                "Existing recording in state {est:?}. Run `phontrol record stop` or `phontrol record discard`."
            ),
        ));
    }
    if est == "committed_local" {
        let committed_path = PathBuf::from(
            existing
                .get("local_out")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if !committed_path.is_file() || !has_valid_mp4_boxes(&committed_path) {
            return Err(PhontrolError::new(
                "record_missing_local",
                format!(
                    "Previous committed recording is missing or invalid at {}.",
                    committed_path.display()
                ),
            ));
        }
        if let Some(old_remote) = existing.get("remote_path").and_then(Value::as_str)
            && !old_remote.is_empty()
        {
            adb.shell_args(serial, &["rm", "-f", old_remote], 8.0, true)?;
        }
        store.clear_record();
    } else if est == "stale_or_failed" {
        store.clear_record();
    }

    let rec_id = format!(
        "{:012x}",
        (unix_secs_f64() * 1_000_000.0) as u64 ^ (std::process::id() as u64)
    );
    let remote_path = format!("{RECORD_REMOTE_DIR}/.phontrol-rec-{rec_id}.mp4");
    let resolved_local = if local_out.is_absolute() {
        local_out.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(local_out)
    };
    let mut journal = json!({
        "status": "starting",
        "rec_id": rec_id,
        "pid": 0,
        "remote_path": remote_path,
        "local_out": resolved_local.to_string_lossy(),
        "overwrite": overwrite,
        "time_limit": time_limit,
        "started_at": unix_secs_f64(),
    });
    store.save_record(&journal)?;

    let tl_s = time_limit.to_string();
    let br_s = bit_rate.to_string();
    let mut sr_args: Vec<&str> = vec!["screenrecord", "--time-limit", &tl_s, "--bit-rate", &br_s];
    if let Some(sz) = size {
        sr_args.push("--size");
        sr_args.push(sz);
    }
    sr_args.push(&remote_path);
    let sr_cmd = quote_shell_args(&sr_args);
    let pid_file = format!("{remote_path}.pid");
    let inner = format!("echo $$ > {}; exec {sr_cmd}", quote_shell_arg(&pid_file));
    let launch_cmd = format!(
        "mkdir -p {} && rm -f {} && (setsid sh -c {} </dev/null >/dev/null 2>&1 &)",
        quote_shell_arg(RECORD_REMOTE_DIR),
        quote_shell_arg(&pid_file),
        quote_shell_arg(&inner),
    );
    adb.run(&["shell", "-n", &launch_cmd], Some(serial), 10.0, true)?;

    let mut pid = 0u32;
    let pid_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < pid_deadline {
        let raw_pid = adb
            .shell_args(serial, &["cat", &pid_file], 4.0, false)
            .unwrap_or_default()
            .trim()
            .to_string();
        if let Ok(p) = raw_pid.parse::<u32>()
            && p > 0
        {
            pid = p;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = adb.shell_args(serial, &["rm", "-f", &pid_file], 4.0, false);
    if pid == 0 {
        journal["status"] = json!("failed");
        store.save_record(&journal)?;
        return Err(PhontrolError::new(
            "record_start_failed",
            "Could not capture screenrecord PID after detached launch.",
        ));
    }
    journal["pid"] = json!(pid);
    store.save_record(&journal)?;

    thread::sleep(Duration::from_millis(350));
    if !is_recorder_pid_alive(adb, serial, pid, &remote_path).unwrap_or(false) {
        if remote_file_exists(adb, serial, &remote_path).unwrap_or(false) {
            journal["status"] = json!("exited_unpulled");
            store.save_record(&journal)?;
        } else {
            journal["status"] = json!("failed");
            store.save_record(&journal)?;
            return Err(PhontrolError::new(
                "record_start_failed",
                "screenrecord exited immediately after launch.",
            ));
        }
    } else {
        journal["status"] = json!("running");
        store.save_record(&journal)?;
    }

    Ok(journal)
}

pub fn record_stop(
    adb: &dyn AdbClient,
    serial: &str,
    store: &DeviceStateStore,
    out_override: Option<&Path>,
    overwrite: bool,
) -> Result<Value> {
    let Some(mut rec) = store.load_record() else {
        return Err(PhontrolError::new(
            "no_active_recording",
            "No recording in progress for this device.",
        ));
    };
    let pid = rec.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let remote_path = rec
        .get("remote_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let recorded_out = PathBuf::from(rec.get("local_out").and_then(Value::as_str).unwrap_or(""));
    let target_out = out_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| recorded_out.clone());
    let allow_overwrite = overwrite
        || rec
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    if rec.get("status").and_then(Value::as_str) == Some("committed_local") {
        if let Some(ov) = out_override
            && ov != recorded_out
        {
            return Err(PhontrolError::validation(
                "record_already_committed",
                format!(
                    "Recording was already saved to {}; cannot redirect to {}.",
                    recorded_out.display(),
                    ov.display()
                ),
            ));
        }
        if !recorded_out.is_file() || !has_valid_mp4_boxes(&recorded_out) {
            return Err(PhontrolError::new(
                "record_missing_local",
                format!(
                    "Committed recording missing or invalid at {}.",
                    recorded_out.display()
                ),
            ));
        }
        let mut remote_cleaned = true;
        if !remote_path.is_empty()
            && adb
                .shell_args(serial, &["rm", "-f", &remote_path], 8.0, true)
                .is_err()
        {
            remote_cleaned = false;
        }
        if remote_cleaned {
            store.clear_record();
        }
        let bytes = fs::metadata(&recorded_out).map(|m| m.len()).unwrap_or(0);
        return Ok(json!({
            "path": recorded_out.to_string_lossy(),
            "bytes": bytes,
            "remote_cleaned": remote_cleaned,
            "status": "completed",
        }));
    }

    if target_out.exists() && !allow_overwrite {
        return Err(PhontrolError::validation(
            "file_exists",
            format!(
                "Local output file already exists: {}. Pass --overwrite to replace it.",
                target_out.display()
            ),
        ));
    }

    if pid > 0 && !remote_path.is_empty() {
        let stop_cmd = format!(
            "if test -r /proc/{pid}/cmdline && grep -aq -- screenrecord /proc/{pid}/cmdline && grep -aq -- {} /proc/{pid}/cmdline; then kill -INT {pid}; fi",
            quote_shell_arg(&remote_path)
        );
        let _ = adb.shell_raw(serial, &stop_cmd, 8.0, false);
        let wait_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < wait_deadline {
            if !is_recorder_pid_alive(adb, serial, pid, &remote_path).unwrap_or(true) {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    if !remote_file_exists(adb, serial, &remote_path)? {
        return Err(PhontrolError::new(
            "record_missing_remote",
            format!("Remote recording file is missing or empty: {remote_path}"),
        ));
    }

    if let Some(parent) = target_out.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to create dir: {e}")))?;
    }
    let part_path = target_out.with_file_name(format!(
        ".{}.{}.part",
        target_out
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("rec"),
        std::process::id()
    ));
    let pull_res = (|| -> Result<()> {
        adb.pull_file(serial, &remote_path, &part_path, 120.0)?;
        if !has_valid_mp4_boxes(&part_path) {
            return Err(PhontrolError::new(
                "invalid_mp4",
                "Pulled MP4 failed ISO BMFF validation (missing valid ftyp/moov/mdat boxes).",
            ));
        }
        fs::rename(&part_path, &target_out)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to finalize MP4: {e}")))?;
        Ok(())
    })();
    if let Err(err) = pull_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    rec["status"] = json!("committed_local");
    rec["local_out"] = json!(target_out.to_string_lossy());
    store.save_record(&rec)?;

    let mut remote_cleaned = true;
    if adb
        .shell_args(serial, &["rm", "-f", &remote_path], 8.0, true)
        .is_err()
    {
        remote_cleaned = false;
    }
    if remote_cleaned {
        store.clear_record();
    }

    let bytes = fs::metadata(&target_out).map(|m| m.len()).unwrap_or(0);
    Ok(json!({
        "path": target_out.to_string_lossy(),
        "bytes": bytes,
        "remote_cleaned": remote_cleaned,
        "status": "completed",
    }))
}

pub fn record_discard(
    adb: &dyn AdbClient,
    serial: &str,
    store: &DeviceStateStore,
) -> Result<Value> {
    let Some(rec) = store.load_record() else {
        return Ok(json!({ "discarded": false, "status": "idle" }));
    };
    let pid = rec.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let remote_path = rec
        .get("remote_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if pid > 0 && !remote_path.is_empty() {
        let cmd = format!(
            "if test -r /proc/{pid}/cmdline && grep -aq -- screenrecord /proc/{pid}/cmdline && grep -aq -- {} /proc/{pid}/cmdline; then kill -INT {pid}; fi",
            quote_shell_arg(&remote_path)
        );
        let _ = adb.shell_raw(serial, &cmd, 8.0, false);
        thread::sleep(Duration::from_millis(300));
    }
    if !remote_path.is_empty() {
        let _ = adb.shell_args(serial, &["rm", "-f", &remote_path], 8.0, false);
    }
    store.clear_record();
    Ok(json!({ "discarded": true, "remote_path": remote_path }))
}
