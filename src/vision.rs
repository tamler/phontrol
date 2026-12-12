use std::collections::HashSet;
use std::path::Path;

use image::{DynamicImage, GrayImage, Rgba, RgbaImage, imageops::FilterType};
use serde_json::{Value, json};

use crate::errors::{PhontrolError, Result};
use crate::screen::Element;

pub const MIN_GRID_STEP: u32 = 50;
pub const MAX_GRID_STEP: u32 = 1000;
pub const MAX_TEMPLATE_SCALES: usize = 5;

pub fn parse_crop_rect(spec: &str, img_w: u32, img_h: u32) -> Result<(u32, u32, u32, u32)> {
    let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(PhontrolError::validation(
            "invalid_crop",
            format!("Crop must be 'x,y,w,h' (4 integers), got {spec:?}."),
        ));
    }
    let vals: std::result::Result<Vec<i64>, _> = parts.iter().map(|p| p.parse::<i64>()).collect();
    let Ok(v) = vals else {
        return Err(PhontrolError::validation(
            "invalid_crop",
            format!("Crop coordinates must be integers, got {spec:?}."),
        ));
    };
    let (x, y, w, h) = (v[0], v[1], v[2], v[3]);
    if x < 0 || y < 0 || w <= 0 || h <= 0 {
        return Err(PhontrolError::validation(
            "invalid_crop",
            format!("Crop requires x>=0, y>=0, w>0, h>0; got {spec:?}."),
        ));
    }
    let (Ok(ux), Ok(uy), Ok(uw), Ok(uh)) = (
        u32::try_from(x),
        u32::try_from(y),
        u32::try_from(w),
        u32::try_from(h),
    ) else {
        return Err(PhontrolError::validation(
            "invalid_crop",
            format!("Crop coordinates out of 32-bit range: {spec:?}."),
        ));
    };
    if ux >= img_w || uy >= img_h {
        return Err(PhontrolError::validation(
            "invalid_crop",
            format!("Crop origin ({ux},{uy}) is outside image dimensions {img_w}x{img_h}."),
        ));
    }
    let right = ux.saturating_add(uw).min(img_w);
    let bottom = uy.saturating_add(uh).min(img_h);
    if right <= ux || bottom <= uy {
        return Err(PhontrolError::validation(
            "invalid_crop",
            format!("Crop {spec:?} produced an empty region."),
        ));
    }
    Ok((ux, uy, right - ux, bottom - uy))
}

pub fn parse_scales(spec: &str) -> Result<Vec<f64>> {
    let parts: Vec<&str> = spec
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > MAX_TEMPLATE_SCALES {
        return Err(PhontrolError::validation(
            "invalid_scales",
            format!(
                "Specify 1 to {MAX_TEMPLATE_SCALES} scale factors (e.g. '1.0' or '0.8,1.0,1.2')."
            ),
        ));
    }
    let mut scales = Vec::with_capacity(parts.len());
    for p in parts {
        let val: f64 = p.parse().map_err(|_| {
            PhontrolError::validation("invalid_scales", format!("Invalid scale factor {p:?}."))
        })?;
        if !val.is_finite() || !(0.25..=3.0).contains(&val) {
            return Err(PhontrolError::validation(
                "invalid_scales",
                format!("Scale factor must be in 0.25..3.0, got {val}."),
            ));
        }
        scales.push(val);
    }
    Ok(scales)
}

// --- Zero-dependency crisp 5x7 bitmap font for badges & coordinate grids ---

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        ']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        _ => [0b00000; 7],
    }
}

fn blend_px(img: &mut RgbaImage, x: u32, y: u32, c: Rgba<u8>) {
    if x >= img.width() || y >= img.height() {
        return;
    }
    let dst = img.get_pixel_mut(x, y);
    let a = c[3] as u32;
    let inv = 255 - a;
    dst[0] = ((c[0] as u32 * a + dst[0] as u32 * inv) / 255) as u8;
    dst[1] = ((c[1] as u32 * a + dst[1] as u32 * inv) / 255) as u8;
    dst[2] = ((c[2] as u32 * a + dst[2] as u32 * inv) / 255) as u8;
    dst[3] = 255;
}

fn fill_rect(img: &mut RgbaImage, x1: u32, y1: u32, x2: u32, y2: u32, c: Rgba<u8>) {
    let w = img.width();
    let h = img.height();
    for y in y1.min(h)..y2.min(h) {
        for x in x1.min(w)..x2.min(w) {
            blend_px(img, x, y, c);
        }
    }
}

fn stroke_rect(
    img: &mut RgbaImage,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    thickness: u32,
    c: Rgba<u8>,
) {
    if x2 <= x1 || y2 <= y1 {
        return;
    }
    fill_rect(img, x1, y1, x2, y1.saturating_add(thickness).min(y2), c);
    fill_rect(img, x1, y2.saturating_sub(thickness).max(y1), x2, y2, c);
    fill_rect(img, x1, y1, x1.saturating_add(thickness).min(x2), y2, c);
    fill_rect(img, x2.saturating_sub(thickness).max(x1), y1, x2, y2, c);
}

fn draw_badge(
    img: &mut RgbaImage,
    x: u32,
    y: u32,
    text: &str,
    scale: u32,
    bg: Rgba<u8>,
    fg: Rgba<u8>,
) {
    let char_w = 6 * scale;
    let char_h = 7 * scale;
    let pad = 3 * scale.max(1);
    let tw = (text.chars().count() as u32).saturating_mul(char_w);
    let bw = tw + pad * 2;
    let bh = char_h + pad * 2;
    let bx = x.min(img.width().saturating_sub(bw));
    let by = y.min(img.height().saturating_sub(bh));
    fill_rect(img, bx, by, bx + bw, by + bh, bg);
    for (ci, ch) in text.chars().enumerate() {
        let bits = glyph_5x7(ch);
        let gx = bx + pad + (ci as u32) * char_w;
        let gy = by + pad;
        for (row, &mask) in bits.iter().enumerate() {
            for col in 0..5u32 {
                if (mask >> (4 - col)) & 1 == 1 {
                    fill_rect(
                        img,
                        gx + col * scale,
                        gy + (row as u32) * scale,
                        gx + (col + 1) * scale,
                        gy + (row as u32 + 1) * scale,
                        fg,
                    );
                }
            }
        }
    }
}

pub fn draw_grid_overlay(
    img: &DynamicImage,
    step: u32,
    scale: f64,
    origin: (u32, u32),
) -> Result<DynamicImage> {
    if !(MIN_GRID_STEP..=MAX_GRID_STEP).contains(&step) {
        return Err(PhontrolError::validation(
            "invalid_grid_step",
            format!("--grid-step must be between {MIN_GRID_STEP} and {MAX_GRID_STEP}, got {step}."),
        ));
    }
    let mut out = img.to_rgba8();
    let (w, h) = out.dimensions();
    let (ox, oy) = origin;
    let dev_right = ox + (w as f64 / scale).round() as u32;
    let dev_bottom = oy + (h as f64 / scale).round() as u32;
    let line_c = Rgba([56, 189, 248, 105]);
    let bg = Rgba([9, 13, 22, 200]);
    let fg = Rgba([125, 211, 252, 250]);
    let font_scale = if w >= 600 { 2 } else { 1 };

    let first_x = if ox % step == 0 {
        ox
    } else {
        (ox / step + 1) * step
    };
    let mut dx = first_x;
    while dx <= dev_right {
        let px = ((dx - ox) as f64 * scale).round() as u32;
        if px < w {
            fill_rect(&mut out, px, 0, px + 1, h, line_c);
            if dx > ox {
                draw_badge(&mut out, px + 2, 2, &dx.to_string(), font_scale, bg, fg);
            }
        }
        dx += step;
    }

    let first_y = if oy % step == 0 {
        oy
    } else {
        (oy / step + 1) * step
    };
    let mut dy = first_y;
    while dy <= dev_bottom {
        let py = ((dy - oy) as f64 * scale).round() as u32;
        if py < h {
            fill_rect(&mut out, 0, py, w, py + 1, line_c);
            if dy > oy {
                draw_badge(&mut out, 2, py + 2, &dy.to_string(), font_scale, bg, fg);
            }
        }
        dy += step;
    }

    Ok(DynamicImage::ImageRgba8(out))
}

pub fn draw_annotations(
    img: &DynamicImage,
    elements: &[Element],
    scale: f64,
    origin: (u32, u32),
) -> (DynamicImage, Vec<Value>) {
    let mut out = img.to_rgba8();
    let (w, h) = out.dimensions();
    let (ox, oy) = (origin.0 as i32, origin.1 as i32);
    let font_scale = if w >= 600 { 2 } else { 1 };
    let mut annotations = Vec::new();
    let mut ocr_idx = 0usize;

    for elem in elements {
        if elem.bounds.empty() {
            continue;
        }
        let bx1_dev = elem.bounds.x;
        let by1_dev = elem.bounds.y;
        let bx2_dev = elem.bounds.x + elem.bounds.w;
        let by2_dev = elem.bounds.y + elem.bounds.h;
        let x1 = ((bx1_dev - ox) as f64 * scale).round() as i32;
        let y1 = ((by1_dev - oy) as f64 * scale).round() as i32;
        let x2 = ((bx2_dev - ox) as f64 * scale).round() as i32;
        let y2 = ((by2_dev - oy) as f64 * scale).round() as i32;
        if x2 <= 0 || y2 <= 0 || x1 >= w as i32 || y1 >= h as i32 {
            continue;
        }
        let cx1 = x1.max(0) as u32;
        let cy1 = y1.max(0) as u32;
        let cx2 = x2.min(w as i32) as u32;
        let cy2 = y2.min(h as i32) as u32;
        if cx2 <= cx1 || cy2 <= cy1 {
            continue;
        }

        let (tag, border, fill, badge_bg, badge_fg) = if elem.source == "ocr" {
            ocr_idx += 1;
            (
                format!("O{ocr_idx}"),
                Rgba([251, 191, 36, 230]),
                Rgba([251, 191, 36, 32]),
                Rgba([180, 83, 9, 235]),
                Rgba([254, 243, 199, 255]),
            )
        } else {
            let clickable = elem.states.iter().any(|s| s == "clickable");
            let t = if !elem.ref_id.is_empty() {
                elem.ref_id.clone()
            } else {
                elem.role.clone()
            };
            if clickable {
                (
                    t,
                    Rgba([16, 185, 129, 230]),
                    Rgba([16, 185, 129, 28]),
                    Rgba([6, 95, 70, 235]),
                    Rgba([240, 253, 250, 255]),
                )
            } else {
                (
                    t,
                    Rgba([56, 189, 248, 215]),
                    Rgba([56, 189, 248, 22]),
                    Rgba([12, 74, 110, 235]),
                    Rgba([240, 253, 250, 255]),
                )
            }
        };

        fill_rect(&mut out, cx1, cy1, cx2, cy2, fill);
        stroke_rect(&mut out, cx1, cy1, cx2, cy2, 2, border);
        let badge_h = 7 * font_scale + 6 * font_scale;
        let by = cy1.saturating_sub(badge_h);
        draw_badge(&mut out, cx1, by, &tag, font_scale, badge_bg, badge_fg);

        annotations.push(json!({
            "tag": tag,
            "ref": if elem.ref_id.is_empty() { Value::Null } else { Value::String(elem.ref_id.clone()) },
            "source": elem.source,
            "role": elem.role,
            "label": elem.label,
            "center": [elem.bounds.cx(), elem.bounds.cy()],
            "bounds": [bx1_dev, by1_dev, bx2_dev, by2_dev],
        }));
    }

    (DynamicImage::ImageRgba8(out), annotations)
}

// --- Native Rust Coarse-to-Fine NCC Template Matching (~10-30ms!) ---

#[inline]
#[allow(clippy::too_many_arguments)]
fn ncc_at(
    hay: &[u8],
    hay_w: usize,
    tpl_centered: &[f64],
    tpl_norm: f64,
    tpl_w: usize,
    tpl_h: usize,
    x: usize,
    y: usize,
    tpl_flat: bool,
    tpl_mean: f64,
) -> f64 {
    let n = (tpl_w * tpl_h) as f64;
    let mut s = 0.0f64;
    let mut s2 = 0.0f64;
    let mut dot = 0.0f64;
    let mut idx = 0usize;
    for row in 0..tpl_h {
        let base = (y + row) * hay_w + x;
        let slice = &hay[base..base + tpl_w];
        for &px in slice {
            let fpx = px as f64;
            s += fpx;
            s2 += fpx * fpx;
            dot += fpx * tpl_centered[idx];
            idx += 1;
        }
    }
    if tpl_flat {
        let mean_h = s / n;
        let var_h = (s2 / n - mean_h * mean_h).max(0.0);
        if var_h <= 1.0 && (mean_h - tpl_mean).abs() <= 5.0 {
            return 1.0;
        }
        return (1.0 - (mean_h - tpl_mean).abs() / 255.0 - var_h.sqrt() / 128.0).max(0.0);
    }
    let var_sum = s2 - (s * s) / n;
    if var_sum <= 1e-6 {
        return 0.0;
    }
    dot / (var_sum.sqrt() * tpl_norm)
}

#[inline]
fn sad_coarse(
    hay: &[u8],
    hay_w: usize,
    tpl: &[u8],
    tpl_w: usize,
    tpl_h: usize,
    x: usize,
    y: usize,
) -> u64 {
    let mut total = 0u64;
    for row in 0..tpl_h {
        let hb = (y + row) * hay_w + x;
        let tb = row * tpl_w;
        let h_slice = &hay[hb..hb + tpl_w];
        let t_slice = &tpl[tb..tb + tpl_w];
        for (&a, &b) in h_slice.iter().zip(t_slice.iter()) {
            total += a.abs_diff(b) as u64;
        }
    }
    total
}

fn match_single_scale(hay_gray: &GrayImage, tpl_gray: &GrayImage, top_k: usize) -> (f64, u32, u32) {
    let (hw, hh) = (hay_gray.width() as usize, hay_gray.height() as usize);
    let (tw, th) = (tpl_gray.width() as usize, tpl_gray.height() as usize);
    if tw > hw || th > hh || tw < 2 || th < 2 {
        return (-1.0, 0, 0);
    }

    let tpl_raw = tpl_gray.as_raw();
    let hay_raw = hay_gray.as_raw();
    let n = (tw * th) as f64;
    let tpl_mean: f64 = tpl_raw.iter().map(|&p| p as f64).sum::<f64>() / n;
    let tpl_centered: Vec<f64> = tpl_raw.iter().map(|&p| p as f64 - tpl_mean).collect();
    let tpl_norm = tpl_centered.iter().map(|v| v * v).sum::<f64>().sqrt();
    let tpl_flat = tpl_norm <= 1e-6;

    let min_tpl = tw.min(th);
    let factor = if min_tpl >= 32 && hw.min(hh) >= 240 {
        4usize
    } else if min_tpl >= 14 && hw.min(hh) >= 120 {
        2usize
    } else {
        1usize
    };

    let mut candidates: Vec<(usize, usize)> = Vec::new();
    if factor > 1 {
        let ch_w = (hw / factor).max(2);
        let ch_h = (hh / factor).max(2);
        let ct_w = (tw / factor).max(2);
        let ct_h = (th / factor).max(2);
        if ct_w < ch_w && ct_h < ch_h {
            let ch_img =
                image::imageops::resize(hay_gray, ch_w as u32, ch_h as u32, FilterType::Triangle);
            let ct_img =
                image::imageops::resize(tpl_gray, ct_w as u32, ct_h as u32, FilterType::Triangle);
            let ch_raw = ch_img.as_raw();
            let ct_raw = ct_img.as_raw();
            let max_cx = ch_w - ct_w;
            let max_cy = ch_h - ct_h;
            let coarse_stride = if max_cx * max_cy > 8000 { 2 } else { 1 };
            let mut scored = Vec::with_capacity((max_cx + 1) * (max_cy + 1) / coarse_stride);
            for cy in (0..=max_cy).step_by(coarse_stride) {
                for cx in (0..=max_cx).step_by(coarse_stride) {
                    let sad = sad_coarse(ch_raw, ch_w, ct_raw, ct_w, ct_h, cx, cy);
                    scored.push((sad, cx, cy));
                }
            }
            scored.sort_unstable_by_key(|item| item.0);
            let mut picked: Vec<(usize, usize)> = Vec::with_capacity(top_k);
            let min_sep = (ct_w.min(ct_h) / 2).max(2);
            for (_, cx, cy) in scored {
                if picked
                    .iter()
                    .all(|&(px, py)| cx.abs_diff(px) >= min_sep || cy.abs_diff(py) >= min_sep)
                {
                    picked.push((cx, cy));
                    if picked.len() >= top_k {
                        break;
                    }
                }
            }
            for (cx, cy) in picked {
                candidates.push((cx * factor, cy * factor));
            }
        }
    }

    let max_x = hw - tw;
    let max_y = hh - th;
    let mut best_score = -1.0f64;
    let mut best_x = 0usize;
    let mut best_y = 0usize;

    if !candidates.is_empty() {
        let radius = factor * 2;
        let step = if radius >= 4 { 2 } else { 1 };
        let mut visited: HashSet<(usize, usize)> = HashSet::new();
        let mut local_best: Vec<(f64, usize, usize)> = Vec::new();
        for (cx, cy) in candidates {
            let x0 = cx.saturating_sub(radius);
            let x1 = (cx + radius).min(max_x);
            let y0 = cy.saturating_sub(radius);
            let y1 = (cy + radius).min(max_y);
            for y in (y0..=y1).step_by(step) {
                for x in (x0..=x1).step_by(step) {
                    if !visited.insert((x, y)) {
                        continue;
                    }
                    let sc = ncc_at(
                        hay_raw,
                        hw,
                        &tpl_centered,
                        tpl_norm,
                        tw,
                        th,
                        x,
                        y,
                        tpl_flat,
                        tpl_mean,
                    );
                    if sc > best_score {
                        best_score = sc;
                        best_x = x;
                        best_y = y;
                    }
                    local_best.push((sc, x, y));
                }
            }
        }
        local_best.sort_by(|a, b| b.0.total_cmp(&a.0));
        for &(_, rx, ry) in local_best.iter().take(3) {
            for y in ry.saturating_sub(2)..=(ry + 2).min(max_y) {
                for x in rx.saturating_sub(2)..=(rx + 2).min(max_x) {
                    if !visited.insert((x, y)) {
                        continue;
                    }
                    let sc = ncc_at(
                        hay_raw,
                        hw,
                        &tpl_centered,
                        tpl_norm,
                        tw,
                        th,
                        x,
                        y,
                        tpl_flat,
                        tpl_mean,
                    );
                    if sc > best_score {
                        best_score = sc;
                        best_x = x;
                        best_y = y;
                    }
                }
            }
        }
    } else {
        for y in 0..=max_y {
            for x in 0..=max_x {
                let sc = ncc_at(
                    hay_raw,
                    hw,
                    &tpl_centered,
                    tpl_norm,
                    tw,
                    th,
                    x,
                    y,
                    tpl_flat,
                    tpl_mean,
                );
                if sc > best_score {
                    best_score = sc;
                    best_x = x;
                    best_y = y;
                }
            }
        }
    }

    (best_score, best_x as u32, best_y as u32)
}

pub fn find_template_in_image(
    haystack: &DynamicImage,
    template_path: &Path,
    threshold: f64,
    crop: Option<&str>,
    scales: &[f64],
) -> Result<Value> {
    if !template_path.is_file() {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("Template image not found: {}", template_path.display()),
        ));
    }
    if !threshold.is_finite() || !(0.1..=1.0).contains(&threshold) {
        return Err(PhontrolError::validation(
            "invalid_threshold",
            format!("--threshold must be between 0.1 and 1.0, got {threshold}."),
        ));
    }
    let tpl_img = image::open(template_path).map_err(|e| {
        PhontrolError::validation(
            "invalid_image",
            format!(
                "Failed to decode template image {}: {e}",
                template_path.display()
            ),
        )
    })?;

    let (ox, oy, work_hay) = if let Some(spec) = crop {
        let (x, y, w, h) = parse_crop_rect(spec, haystack.width(), haystack.height())?;
        (x, y, haystack.crop_imm(x, y, w, h))
    } else {
        (0u32, 0u32, haystack.clone())
    };

    let hay_gray = work_hay.to_luma8();
    let tpl_base = tpl_img.to_luma8();

    let mut best_score = -1.0f64;
    let mut best_rect = (0u32, 0u32, 0u32, 0u32);
    let mut best_scale = scales.first().copied().unwrap_or(1.0);
    let mut attempted = false;

    for &sc in scales {
        let tw = ((tpl_base.width() as f64) * sc).round().max(2.0) as u32;
        let th = ((tpl_base.height() as f64) * sc).round().max(2.0) as u32;
        if tw > hay_gray.width() || th > hay_gray.height() {
            continue;
        }
        attempted = true;
        let scaled_tpl = if (sc - 1.0).abs() < 1e-6 {
            tpl_base.clone()
        } else {
            image::imageops::resize(&tpl_base, tw, th, FilterType::Lanczos3)
        };
        let (score, x, y) = match_single_scale(&hay_gray, &scaled_tpl, 12);
        if score > best_score {
            best_score = score;
            best_rect = (ox + x, oy + y, ox + x + tw, oy + y + th);
            best_scale = sc;
        }
    }

    if !attempted {
        return Err(PhontrolError::validation(
            "template_too_large",
            format!(
                "Template ({}x{}) is larger than search region ({}x{}).",
                tpl_base.width(),
                tpl_base.height(),
                hay_gray.width(),
                hay_gray.height()
            ),
        ));
    }

    let found = best_score >= threshold;
    let (x1, y1, x2, y2) = best_rect;
    let cx = (x1 + x2) / 2;
    let cy = (y1 + y2) / 2;
    Ok(json!({
        "found": found,
        "score": (best_score.max(0.0) * 10000.0).round() / 10000.0,
        "threshold": threshold,
        "scale": best_scale,
        "center": [cx, cy],
        "bounds": [x1, y1, x2, y2],
        "template": template_path.to_string_lossy(),
    }))
}
