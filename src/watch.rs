use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use serde_json::{Value, json};

use crate::driver::{PhoneDriver, parse_coord};
use crate::errors::{PhontrolError, Result};
use crate::media::capture_pil_image;
use crate::popups::dismiss_popups;
use crate::vision::{find_template_in_image, parse_crop_rect, parse_scales};

pub fn parse_hex_color(spec: &str) -> Result<(u8, u8, u8)> {
    let hex = spec.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PhontrolError::validation(
            "invalid_color",
            format!("Invalid hex color {spec:?}; expected #RRGGBB."),
        ));
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap();
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap();
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap();
    Ok((r, g, b))
}

pub fn sample_pixel_rgb(img: &DynamicImage, x: u32, y: u32, radius: u32) -> Result<(u8, u8, u8)> {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if x >= w || y >= h {
        return Err(PhontrolError::validation(
            "coord_out_of_bounds",
            format!("Coordinate ({x},{y}) is outside image bounds {w}x{h}."),
        ));
    }
    if radius == 0 {
        let p = rgb.get_pixel(x, y);
        return Ok((p[0], p[1], p[2]));
    }
    let x0 = x.saturating_sub(radius);
    let y0 = y.saturating_sub(radius);
    let x1 = x.saturating_add(radius).min(w - 1);
    let y1 = y.saturating_add(radius).min(h - 1);
    let (mut sr, mut sg, mut sb, mut cnt) = (0u64, 0u64, 0u64, 0u64);
    for py in y0..=y1 {
        for px in x0..=x1 {
            let p = rgb.get_pixel(px, py);
            sr += p[0] as u64;
            sg += p[1] as u64;
            sb += p[2] as u64;
            cnt += 1;
        }
    }
    Ok(((sr / cnt) as u8, (sg / cnt) as u8, (sb / cnt) as u8))
}

pub fn color_distance(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let dr = a.0 as f64 - b.0 as f64;
    let dg = a.1 as f64 - b.1 as f64;
    let db = a.2 as f64 - b.2 as f64;
    (dr * dr + dg * dg + db * db).sqrt()
}

pub fn inspect_pixel_in_image(
    img: &DynamicImage,
    coord: &str,
    radius: u32,
    expect_hex: Option<&str>,
    tolerance: f64,
) -> Result<Value> {
    if radius > 50 {
        return Err(PhontrolError::validation(
            "invalid_radius",
            "--radius must be in 0..=50.",
        ));
    }
    if !tolerance.is_finite() || !(0.0..=442.0).contains(&tolerance) {
        return Err(PhontrolError::validation(
            "invalid_tolerance",
            "--tolerance must be in 0..=442.",
        ));
    }
    let (x, y) = parse_coord(coord)?;
    let expected = match expect_hex {
        Some(h) => Some(parse_hex_color(h)?),
        None => None,
    };
    let (r, g, b) = sample_pixel_rgb(img, x as u32, y as u32, radius)?;
    let hex = format!("#{r:02x}{g:02x}{b:02x}");

    let (matched, distance) = if let Some(exp) = expected {
        let d = color_distance((r, g, b), exp);
        (Some(d <= tolerance), Some((d * 100.0).round() / 100.0))
    } else {
        (None, None)
    };

    Ok(json!({
        "x": x,
        "y": y,
        "radius": radius,
        "hex": hex,
        "rgb": [r, g, b],
        "expected": expect_hex,
        "tolerance": tolerance,
        "distance": distance,
        "matched": matched,
    }))
}

pub fn inspect_pixel(
    driver: &PhoneDriver<'_>,
    coord: &str,
    radius: u32,
    expect_hex: Option<&str>,
    tolerance: f64,
) -> Result<Value> {
    let (img, _) = capture_pil_image(driver.adb, &driver.device.serial, 12.0)?;
    inspect_pixel_in_image(&img, coord, radius, expect_hex, tolerance)
}

pub fn diff_screenshots(
    before_path: &Path,
    after_path: &Path,
    out_path: Option<&Path>,
    pixel_threshold: u8,
    crop: Option<&str>,
) -> Result<Value> {
    if !before_path.is_file() {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("Before image not found: {}", before_path.display()),
        ));
    }
    if !after_path.is_file() {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("After image not found: {}", after_path.display()),
        ));
    }
    const MAX_DIFF_PIXELS: u64 = 40_000_000;
    let (bw, bh) = image::image_dimensions(before_path).map_err(|e| {
        PhontrolError::validation(
            "invalid_image",
            format!("Failed to inspect {}: {e}", before_path.display()),
        )
    })?;
    let (aw, ah) = image::image_dimensions(after_path).map_err(|e| {
        PhontrolError::validation(
            "invalid_image",
            format!("Failed to inspect {}: {e}", after_path.display()),
        )
    })?;
    if bw != aw || bh != ah {
        return Err(PhontrolError::validation(
            "size_mismatch",
            format!("Image sizes differ: before={bw}x{bh}, after={aw}x{ah}."),
        ));
    }
    if (bw as u64).saturating_mul(bh as u64) > MAX_DIFF_PIXELS {
        return Err(PhontrolError::validation(
            "image_too_large",
            format!("Image dimensions {bw}x{bh} exceed diff pixel budget ({MAX_DIFF_PIXELS})."),
        ));
    }
    let mut img_a = image::open(before_path).map_err(|e| {
        PhontrolError::validation(
            "invalid_image",
            format!("Failed to decode {}: {e}", before_path.display()),
        )
    })?;
    let mut img_b = image::open(after_path).map_err(|e| {
        PhontrolError::validation(
            "invalid_image",
            format!("Failed to decode {}: {e}", after_path.display()),
        )
    })?;

    let (ox, oy) = if let Some(spec) = crop {
        let (x, y, w, h) = parse_crop_rect(spec, img_a.width(), img_a.height())?;
        img_a = img_a.crop_imm(x, y, w, h);
        img_b = img_b.crop_imm(x, y, w, h);
        (x, y)
    } else {
        (0u32, 0u32)
    };

    let a = img_a.into_rgb8();
    let b = img_b.into_rgb8();
    let (w, h) = a.dimensions();
    let total_px = (w as u64) * (h as u64);
    let mut changed_px = 0u64;
    let mut channel_diff_sum = 0u64;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    let mut viz = out_path.map(|_| RgbImage::new(w, h));
    for y in 0..h {
        for x in 0..w {
            let pa = a.get_pixel(x, y);
            let pb = b.get_pixel(x, y);
            let dr = pa[0].abs_diff(pb[0]);
            let dg = pa[1].abs_diff(pb[1]);
            let db = pa[2].abs_diff(pb[2]);
            let max_ch = dr.max(dg).max(db);
            channel_diff_sum += dr as u64 + dg as u64 + db as u64;
            let changed = max_ch > pixel_threshold;
            if changed {
                changed_px += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            if let Some(ref mut vimg) = viz {
                if changed {
                    // Blend changed pixel with crisp crimson highlight.
                    let nr = ((pb[0] as u16 * 40 + 239 * 60) / 100) as u8;
                    let ng = ((pb[1] as u16 * 40 + 68 * 60) / 100) as u8;
                    let nb = ((pb[2] as u16 * 40 + 68 * 60) / 100) as u8;
                    vimg.put_pixel(x, y, Rgb([nr, ng, nb]));
                } else {
                    // Subtle dimmed grayscale background so diffs pop immediately.
                    let lum = ((pb[0] as u16 * 3 + pb[1] as u16 * 6 + pb[2] as u16) / 14) as u8;
                    vimg.put_pixel(x, y, Rgb([lum, lum, lum]));
                }
            }
        }
    }

    if let (Some(out), Some(vimg)) = (out_path, viz) {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PhontrolError::new("io_error", format!("Failed to create dir: {e}"))
            })?;
        }
        vimg.save_with_format(out, ImageFormat::Png)
            .map_err(|e| PhontrolError::new("io_error", format!("Failed to save diff PNG: {e}")))?;
    }

    let mean_diff = if total_px > 0 {
        channel_diff_sum as f64 / (3.0 * total_px as f64)
    } else {
        0.0
    };
    let changed_pct = if total_px > 0 {
        (changed_px as f64 / total_px as f64) * 100.0
    } else {
        0.0
    };
    let diff_bbox = if changed_px > 0 {
        json!([ox + min_x, oy + min_y, ox + max_x + 1, oy + max_y + 1])
    } else {
        Value::Null
    };

    Ok(json!({
        "before": before_path.to_string_lossy(),
        "after": after_path.to_string_lossy(),
        "out": out_path.map(|p| p.to_string_lossy().to_string()),
        "width": w,
        "height": h,
        "pixel_threshold": pixel_threshold,
        "total_pixels": total_px,
        "changed_pixels": changed_px,
        "changed_pct": (changed_pct * 1000.0).round() / 1000.0,
        "mean_diff": (mean_diff * 1000.0).round() / 1000.0,
        "diff_bbox": diff_bbox,
    }))
}

#[derive(Debug, Clone)]
pub struct WatchSpec {
    pub on_image: Option<PathBuf>,
    pub on_text: Option<String>,
    pub on_color: Option<String>,
    pub use_ocr: bool,
    pub crop: Option<String>,
    pub scales: String,
    pub threshold: f64,
    pub tolerance: f64,
    pub then_action: String,
    pub interval: f64,
    pub cooldown: f64,
    pub max_triggers: usize,
    pub timeout: f64,
}

fn parse_color_trigger(spec: &str) -> Result<(i32, i32, (u8, u8, u8))> {
    let Some((coord_s, hex_s)) = spec.split_once('=') else {
        return Err(PhontrolError::validation(
            "invalid_color_trigger",
            format!("--on-color must be 'x,y=#RRGGBB', got {spec:?}."),
        ));
    };
    let (x, y) = parse_coord(coord_s)?;
    let rgb = parse_hex_color(hex_s)?;
    Ok((x, y, rgb))
}

fn validate_then_action(action: &str) -> Result<()> {
    let a = action.trim();
    if matches!(a, "none" | "tap" | "popup-dismiss") {
        return Ok(());
    }
    if let Some(ms_s) = a.strip_prefix("hold:") {
        let ms: u32 = ms_s.parse().map_err(|_| {
            PhontrolError::validation(
                "invalid_then",
                format!("Invalid hold duration in --then {a:?}."),
            )
        })?;
        if !(50..=600_000).contains(&ms) {
            return Err(PhontrolError::validation(
                "invalid_then",
                "hold:<ms> must be in 50..=600000.",
            ));
        }
        return Ok(());
    }
    if let Some(k) = a.strip_prefix("key:")
        && !k.trim().is_empty()
    {
        return Ok(());
    }
    Err(PhontrolError::validation(
        "invalid_then",
        format!(
            "Invalid --then {a:?}; expected none, tap, hold:<ms>, key:<name>, or popup-dismiss."
        ),
    ))
}

pub fn run_watch(driver: &PhoneDriver<'_>, spec: &WatchSpec) -> Result<Value> {
    if spec.on_image.is_none() && spec.on_text.is_none() && spec.on_color.is_none() {
        return Err(PhontrolError::validation(
            "missing_trigger",
            "Specify at least one trigger: --on-image, --on-text, or --on-color.",
        ));
    }
    validate_then_action(&spec.then_action)?;
    if !spec.timeout.is_finite() || !(0.05..=86_400.0).contains(&spec.timeout) {
        return Err(PhontrolError::validation(
            "invalid_timeout",
            "--timeout must be in 0.05..=86400.",
        ));
    }
    if !spec.interval.is_finite() || !(0.01..=60.0).contains(&spec.interval) {
        return Err(PhontrolError::validation(
            "invalid_interval",
            "--interval must be in 0.01..=60.",
        ));
    }
    if !spec.cooldown.is_finite() || !(0.0..=60.0).contains(&spec.cooldown) {
        return Err(PhontrolError::validation(
            "invalid_cooldown",
            "--cooldown must be in 0..=60.",
        ));
    }
    if let Some(ref text) = spec.on_text
        && text.trim().is_empty()
    {
        return Err(PhontrolError::validation(
            "invalid_text",
            "--on-text cannot be blank.",
        ));
    }
    if !spec.tolerance.is_finite() || !(0.0..=442.0).contains(&spec.tolerance) {
        return Err(PhontrolError::validation(
            "invalid_tolerance",
            "--tolerance must be in 0..=442.",
        ));
    }
    if !spec.threshold.is_finite() || !(0.0..=1.0).contains(&spec.threshold) {
        return Err(PhontrolError::validation(
            "invalid_threshold",
            "--threshold must be in 0..=1.",
        ));
    }
    let parsed_scales = parse_scales(&spec.scales)?;
    if let Some(ref p) = spec.on_image
        && !p.is_file()
    {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("Template image not found: {}", p.display()),
        ));
    }
    let parsed_color = match spec.on_color.as_deref() {
        Some(c) => Some(parse_color_trigger(c)?),
        None => None,
    };
    let crop_rect = match spec.crop.as_deref() {
        Some(c) => Some(parse_crop_rect(c, 100_000, 100_000)?),
        None => None,
    };
    if let (Some((cx, cy, _)), Some((rx, ry, rw, rh))) = (parsed_color, crop_rect) {
        let (ux, uy) = (cx as u32, cy as u32);
        if ux < rx || uy < ry || ux >= rx.saturating_add(rw) || uy >= ry.saturating_add(rh) {
            return Err(PhontrolError::validation(
                "color_outside_crop",
                format!("--on-color coordinate ({cx},{cy}) lies outside --crop."),
            ));
        }
    }

    const MAX_STORED_TRIGGER_RECORDS: usize = 200;
    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(spec.timeout);
    let mut triggers: Vec<Value> = Vec::new();
    let mut triggers_count = 0usize;
    let mut polls = 0u64;
    let mut successful_polls = 0u64;
    let mut last_error: Option<PhontrolError> = None;

    loop {
        let rem_now = deadline.saturating_duration_since(Instant::now());
        if rem_now.is_zero() {
            break;
        }
        polls += 1;
        let cap_timeout = rem_now.as_secs_f64().clamp(0.1, 8.0);

        let mut hit_kind: Option<&str> = None;
        let mut hit_xy: Option<(i32, i32)> = None;
        let mut hit_detail = json!({});
        let mut poll_ok = false;

        // Capture frame once if image or color trigger is active.
        if spec.on_image.is_some() || parsed_color.is_some() {
            match capture_pil_image(driver.adb, &driver.device.serial, cap_timeout) {
                Ok((img, _)) => {
                    poll_ok = true;
                    if let Some(ref tpl) = spec.on_image {
                        let res = find_template_in_image(
                            &img,
                            tpl,
                            spec.threshold,
                            spec.crop.as_deref(),
                            &parsed_scales,
                        )?;
                        if res["found"].as_bool() == Some(true) {
                            hit_kind = Some("image");
                            hit_xy = Some((
                                res["center"][0].as_i64().unwrap_or(0) as i32,
                                res["center"][1].as_i64().unwrap_or(0) as i32,
                            ));
                            hit_detail = res;
                        }
                    }
                    if hit_kind.is_none()
                        && let Some((cx, cy, target_rgb)) = parsed_color
                    {
                        let actual = sample_pixel_rgb(&img, cx as u32, cy as u32, 0)?;
                        let dist = color_distance(actual, target_rgb);
                        if dist <= spec.tolerance {
                            hit_kind = Some("color");
                            hit_xy = Some((cx, cy));
                            hit_detail = json!({
                                "x": cx,
                                "y": cy,
                                "hex": format!("#{:02x}{:02x}{:02x}", actual.0, actual.1, actual.2),
                                "distance": (dist * 100.0).round() / 100.0,
                            });
                        }
                    }
                }
                Err(e) => {
                    last_error = Some(e);
                }
            }
        }

        if hit_kind.is_none()
            && let Some(ref query) = spec.on_text
        {
            let rem_text = deadline.saturating_duration_since(Instant::now());
            if !rem_text.is_zero() {
                let mode = if spec.use_ocr { "on" } else { "off" };
                match driver.capture_snapshot_once(mode, rem_text.as_secs_f64().clamp(0.1, 8.0)) {
                    Ok((snap, _, _)) if !snap.capture_uncertain => {
                        poll_ok = true;
                        let needle = query.to_lowercase();
                        if let Some(e) =
                            snap.elements
                                .iter()
                                .chain(snap.ocr_elements.iter())
                                .find(|el| {
                                    if el.label.is_empty()
                                        || !el.label.to_lowercase().contains(&needle)
                                    {
                                        return false;
                                    }
                                    if let Some((rx, ry, rw, rh)) = crop_rect {
                                        let cx = el.bounds.cx();
                                        let cy = el.bounds.cy();
                                        if cx < rx as i32
                                            || cy < ry as i32
                                            || cx >= rx.saturating_add(rw) as i32
                                            || cy >= ry.saturating_add(rh) as i32
                                        {
                                            return false;
                                        }
                                    }
                                    true
                                })
                        {
                            hit_kind = Some("text");
                            hit_xy = Some((e.bounds.cx(), e.bounds.cy()));
                            hit_detail = json!({
                                "label": e.label,
                                "source": e.source,
                                "center": [e.bounds.cx(), e.bounds.cy()],
                            });
                        }
                    }
                    Ok(_) => {
                        last_error = Some(PhontrolError::new(
                            "capture_uncertain",
                            "Screen capture was uncertain.",
                        ));
                    }
                    Err(e) => {
                        last_error = Some(e);
                    }
                }
            }
        }

        if poll_ok {
            successful_polls += 1;
        }

        if let Some(kind) = hit_kind {
            // Recheck monotonic deadline BEFORE mutating the device.
            let rem_act = deadline.saturating_duration_since(Instant::now());
            if rem_act.is_zero() {
                break;
            }
            let action = spec.then_action.trim();
            let action_res = if action == "none" {
                json!({ "action": "none" })
            } else {
                // Acquire device lock only around the actual mutation so observation never blocks other commands.
                let _lock = driver.store.lock(rem_act.as_secs_f64().clamp(0.1, 10.0))?;
                if action == "tap" {
                    let (x, y) = hit_xy.unwrap_or((0, 0));
                    driver.tap(&format!("{x},{y}"), None, false, false, false)?
                } else if let Some(ms_s) = action.strip_prefix("hold:") {
                    let ms: u32 = ms_s.parse().unwrap_or(1000);
                    let (x, y) = hit_xy.unwrap_or((0, 0));
                    driver.hold(&format!("{x},{y}"), ms, false, false)?
                } else if let Some(key) = action.strip_prefix("key:") {
                    driver.press_key(key.trim())?
                } else if action == "popup-dismiss" {
                    // Use non-granting "dismiss" policy (never silently grant Android permissions).
                    dismiss_popups(driver, "dismiss", 3, false, 0.35)?
                } else {
                    json!({})
                }
            };

            triggers_count += 1;
            if triggers.len() < MAX_STORED_TRIGGER_RECORDS {
                triggers.push(json!({
                    "at_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                    "trigger": kind,
                    "match": hit_detail,
                    "then": action,
                    "result": action_res,
                }));
            }

            if spec.max_triggers > 0 && triggers_count >= spec.max_triggers {
                break;
            }
            if spec.cooldown > 0.0 {
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(Duration::from_secs_f64(spec.cooldown).min(rem));
                continue;
            }
        }

        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        thread::sleep(Duration::from_secs_f64(spec.interval).min(rem));
    }

    if successful_polls == 0 {
        return Err(last_error.unwrap_or_else(|| {
            PhontrolError::device(
                "watch_capture_failed",
                "Watch completed 0 successful screen observations.",
            )
        }));
    }

    if spec.max_triggers > 0 && triggers_count == 0 {
        return Err(PhontrolError::timeout(
            format!(
                "Watch timed out after {:.1}s with 0 triggers.",
                started.elapsed().as_secs_f64()
            ),
            Some(json!({ "polls": polls, "successful_polls": successful_polls })),
        ));
    }

    Ok(json!({
        "triggers_count": triggers_count,
        "triggers_truncated": triggers_count > triggers.len(),
        "polls": polls,
        "successful_polls": successful_polls,
        "elapsed_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
        "triggers": triggers,
    }))
}
