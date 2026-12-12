use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde_json::{Value, json};

use crate::adb::validate_package_name;
use crate::diagnostics::{fetch_package_logs, fetch_vitals};
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::media::{capture_pil_image, frame_mean_diff};
use crate::state::{atomic_write_json, atomic_write_text};

const MAX_RING_BYTES: usize = 64 * 1024 * 1024;
const FFMPEG_TIMEOUT_SECS: f64 = 30.0;

struct RingFrame {
    ts_sec: f64,
    jpeg: Vec<u8>,
    frame_diff: f64,
}

#[derive(Debug, Clone)]
pub struct DashcamConfig {
    pub pkg: Option<String>,
    pub buffer_secs: f64,
    pub duration_secs: f64,
    pub fps: f64,
    pub max_dim: u32,
    pub quality: u8,
    pub stop_on_crash: bool,
}

fn find_ffmpeg() -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join("ffmpeg");
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

fn encode_frame_jpeg(img: &image::DynamicImage, max_dim: u32, quality: u8) -> Result<Vec<u8>> {
    let (w, h) = (img.width(), img.height());
    let resized = if max_dim > 0 && w.max(h) > max_dim {
        let sc = max_dim as f64 / w.max(h) as f64;
        let nw = ((w as f64 * sc).round() as u32).max(1);
        let nh = ((h as f64 * sc).round() as u32).max(1);
        img.resize_exact(nw, nh, FilterType::Triangle)
    } else {
        img.clone()
    };
    let rgb = resized.into_rgb8();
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

fn run_ffmpeg_bounded(
    ffmpeg: &str,
    frames_dir: &Path,
    out_mp4: &Path,
    framerate: f64,
    frame_count: usize,
) -> std::result::Result<(), String> {
    let fps_str = format!("{:.3}", framerate.clamp(0.2, 30.0));
    let count_str = frame_count.to_string();
    let pattern = frames_dir.join("frame_%04d.jpg");
    let mut child = Command::new(ffmpeg)
        .args(["-y", "-framerate", &fps_str, "-i"])
        .arg(&pattern)
        .args([
            "-frames:v",
            &count_str,
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
        ])
        .arg(out_mp4)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs_f64(FFMPEG_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if st.success() && out_mp4.is_file() {
                    return Ok(());
                }
                return Err(format!("ffmpeg exited with status {:?}", st.code()));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("ffmpeg timed out after {FFMPEG_TIMEOUT_SECS:.0}s"));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("ffmpeg wait error: {e}"));
            }
        }
    }
}

/// Rolling in-memory frame & crash/ANR dashcam capture for any game engine (Unity/Godot/Vulkan/OpenGL).
pub fn run_dashcam(driver: &PhoneDriver<'_>, out_dir: &Path, cfg: &DashcamConfig) -> Result<Value> {
    if let Some(ref p) = cfg.pkg {
        validate_package_name(p)?;
    } else if cfg.stop_on_crash {
        return Err(PhontrolError::validation(
            "missing_pkg",
            "--stop-on-crash requires --pkg <package>.",
        ));
    }
    if !cfg.buffer_secs.is_finite() || !(1.0..=300.0).contains(&cfg.buffer_secs) {
        return Err(PhontrolError::validation(
            "invalid_buffer",
            "--buffer-secs must be in 1..=300.",
        ));
    }
    if !cfg.duration_secs.is_finite() || !(0.5..=3600.0).contains(&cfg.duration_secs) {
        return Err(PhontrolError::validation(
            "invalid_duration",
            "--duration must be in 0.5..=3600.",
        ));
    }
    if !cfg.fps.is_finite() || !(0.2..=15.0).contains(&cfg.fps) {
        return Err(PhontrolError::validation(
            "invalid_fps",
            "--fps must be in 0.2..=15.",
        ));
    }
    if !(1..=95).contains(&cfg.quality) {
        return Err(PhontrolError::validation(
            "invalid_quality",
            "--quality must be in 1..=95.",
        ));
    }

    let resolved_out = if out_dir.is_absolute() {
        out_dir.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(out_dir)
    };
    fs::create_dir_all(&resolved_out).map_err(|e| {
        PhontrolError::new("io_error", format!("Failed to create dashcam dir: {e}"))
    })?;

    let mut ring: VecDeque<RingFrame> = VecDeque::new();
    let mut ring_bytes = 0usize;
    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(cfg.duration_secs);
    let interval = Duration::from_secs_f64(1.0 / cfg.fps);
    let crash_poll_interval = Duration::from_secs_f64((cfg.duration_secs / 3.0).clamp(0.25, 2.0));

    let mut prev_img: Option<image::DynamicImage> = None;
    let mut total_captured = 0u64;
    let mut active_frames = 0u64;
    let mut frozen_frames = 0u64;
    let mut crash_detected = false;
    let mut stopped_early_on_crash = false;
    let mut last_crash_check = Instant::now();
    let mut last_capture_err: Option<PhontrolError> = None;

    while Instant::now() < deadline {
        let tick = Instant::now();
        let rem_cap = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .clamp(0.2, 6.0);
        match capture_pil_image(driver.adb, &driver.device.serial, rem_cap) {
            Ok((img, _)) => {
                let diff = prev_img
                    .as_ref()
                    .map(|p| frame_mean_diff(p, &img))
                    .unwrap_or(0.0);
                if total_captured > 0 {
                    if diff < 0.2 {
                        frozen_frames += 1;
                    } else {
                        active_frames += 1;
                    }
                }
                match encode_frame_jpeg(&img, cfg.max_dim, cfg.quality) {
                    Ok(jpeg) => {
                        let ts_sec = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
                        ring_bytes += jpeg.len();
                        ring.push_back(RingFrame {
                            ts_sec,
                            jpeg,
                            frame_diff: (diff * 100.0).round() / 100.0,
                        });
                        // Evict frames outside the requested time window or exceeding 64 MiB ring budget.
                        while ring.len() > 1 {
                            let oldest_ts = ring.front().map(|f| f.ts_sec).unwrap_or(ts_sec);
                            if (ts_sec - oldest_ts) > cfg.buffer_secs || ring_bytes > MAX_RING_BYTES
                            {
                                if let Some(ev) = ring.pop_front() {
                                    ring_bytes = ring_bytes.saturating_sub(ev.jpeg.len());
                                }
                            } else {
                                break;
                            }
                        }
                        prev_img = Some(img);
                        total_captured += 1;
                    }
                    Err(e) => last_capture_err = Some(e),
                }
            }
            Err(e) => last_capture_err = Some(e),
        }

        if cfg.stop_on_crash
            && let Some(ref p) = cfg.pkg
            && last_crash_check.elapsed() >= crash_poll_interval
        {
            last_crash_check = Instant::now();
            let since = (started.elapsed().as_secs()).max(1);
            if let Ok(cdata) = fetch_package_logs(
                driver.adb,
                &driver.device.serial,
                p,
                Some(since),
                50,
                "E",
                true,
                false,
                5.0,
            ) && cdata["count"].as_u64().unwrap_or(0) > 0
            {
                crash_detected = true;
                stopped_early_on_crash = true;
                break;
            }
        }

        let elapsed_tick = tick.elapsed();
        if elapsed_tick < interval {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            thread::sleep((interval - elapsed_tick).min(rem));
        }
    }

    if total_captured == 0 || ring.is_empty() {
        return Err(last_capture_err.unwrap_or_else(|| {
            PhontrolError::device(
                "capture_failed",
                "Dashcam captured 0 frames; refusing to report success.",
            )
        }));
    }

    let elapsed = started.elapsed().as_secs_f64().max(0.01);

    // Collect crash logs & vitals BEFORE running ffmpeg so relative windows do not drift.
    let mut crash_lines = 0usize;
    let mut diagnostics_available = cfg.pkg.is_none();
    let mut diagnostics_error: Option<String> = None;
    let mut crash_payload: Option<(Value, String)> = None;
    if let Some(ref p) = cfg.pkg {
        let since_sec = (elapsed.ceil() as u64).max(1);
        match fetch_package_logs(
            driver.adb,
            &driver.device.serial,
            p,
            Some(since_sec),
            300,
            "E",
            true,
            false,
            10.0,
        ) {
            Ok(cdata) => {
                diagnostics_available = true;
                crash_lines = cdata["count"].as_u64().unwrap_or(0) as usize;
                if crash_lines > 0 {
                    crash_detected = true;
                }
                let log_text: String = cdata["entries"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|e| e["line"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                crash_payload = Some((cdata, log_text));
            }
            Err(e) => {
                diagnostics_available = false;
                diagnostics_error = Some(e.message);
            }
        }
    }
    let vitals_res = fetch_vitals(driver.adb, &driver.device.serial, cfg.pkg.as_deref(), 10.0).ok();

    // Clean any previous recording artifacts in out_dir so old frames/videos never mix with this run.
    let frames_dir = resolved_out.join("frames");
    if frames_dir.exists() {
        let _ = fs::remove_dir_all(&frames_dir);
    }
    for stale in [
        "dashcam.mp4",
        "crashes.json",
        "logs.txt",
        "vitals.json",
        "timeline.json",
    ] {
        let _ = fs::remove_file(resolved_out.join(stale));
    }
    fs::create_dir_all(&frames_dir)
        .map_err(|e| PhontrolError::new("io_error", format!("Failed to create frames dir: {e}")))?;

    let mut timeline = Vec::with_capacity(ring.len());
    for (idx, frame) in ring.iter().enumerate() {
        let fname = format!("frame_{:04}.jpg", idx + 1);
        fs::write(frames_dir.join(&fname), &frame.jpeg)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to write frame: {e}")))?;
        timeline.push(json!({
            "file": fname,
            "ts_sec": frame.ts_sec,
            "frame_diff": frame.frame_diff,
        }));
    }
    atomic_write_json(
        &resolved_out.join("timeline.json"),
        &json!({ "frames": timeline }),
    )?;

    if let Some((cdata, log_text)) = crash_payload {
        atomic_write_json(&resolved_out.join("crashes.json"), &cdata)?;
        atomic_write_text(&resolved_out.join("logs.txt"), &log_text)?;
    }
    if let Some(vitals) = vitals_res {
        atomic_write_json(&resolved_out.join("vitals.json"), &vitals)?;
    }

    let retained_span = match (ring.front(), ring.back()) {
        (Some(first), Some(last)) if ring.len() > 1 => (last.ts_sec - first.ts_sec).max(0.1),
        _ => (1.0 / cfg.fps).max(0.1),
    };
    let encode_fps = if ring.len() > 1 {
        ((ring.len() - 1) as f64 / retained_span).clamp(0.2, 30.0)
    } else {
        cfg.fps.clamp(0.2, 30.0)
    };

    // Optional bounded MP4 assembly via ffmpeg if installed on PATH.
    let mut video_path: Option<String> = None;
    let mut video_error: Option<String> = None;
    if let Some(ffmpeg) = find_ffmpeg() {
        let out_mp4 = resolved_out.join("dashcam.mp4");
        match run_ffmpeg_bounded(&ffmpeg, &frames_dir, &out_mp4, encode_fps, ring.len()) {
            Ok(()) => video_path = Some(out_mp4.to_string_lossy().to_string()),
            Err(err_msg) => video_error = Some(err_msg),
        }
    }

    let summary = json!({
        "status": if crash_detected { "crash_detected" } else { "completed" },
        "stopped_early_on_crash": stopped_early_on_crash,
        "out_dir": resolved_out.to_string_lossy(),
        "package": cfg.pkg,
        "elapsed_sec": (elapsed * 100.0).round() / 100.0,
        "retained_span_sec": (retained_span * 100.0).round() / 100.0,
        "total_frames_captured": total_captured,
        "ring_frames_saved": ring.len(),
        "ring_bytes": ring_bytes,
        "effective_fps": ((total_captured as f64 / elapsed) * 100.0).round() / 100.0,
        "encode_fps": (encode_fps * 100.0).round() / 100.0,
        "active_frames": active_frames,
        "frozen_frames": frozen_frames,
        "crash_lines": crash_lines,
        "diagnostics_available": diagnostics_available,
        "diagnostics_error": diagnostics_error,
        "video": video_path,
        "video_error": video_error,
        "frames_dir": frames_dir.to_string_lossy(),
    });
    atomic_write_json(&resolved_out.join("summary.json"), &summary)?;
    Ok(summary)
}
