from __future__ import annotations

import math
from pathlib import Path
from typing import Any

from PIL import Image, ImageDraw, ImageFont

from phontrol.errors import ValidationError
from phontrol.screen import Element

MIN_GRID_STEP = 50
MAX_GRID_STEP = 1000
MAX_TEMPLATE_SCALES = 5


def parse_crop_rect(spec: str, img_w: int, img_h: int) -> tuple[int, int, int, int]:
    """Parse `x,y,w,h` crop specification and validate against image dimensions.

    Returns Pillow `(left, top, right, bottom)` box.
    """
    parts = [p.strip() for p in spec.split(",")]
    if len(parts) != 4:
        raise ValidationError("invalid_crop", f"Crop must be 'x,y,w,h' (4 integers), got {spec!r}.")
    try:
        x, y, w, h = (int(p) for p in parts)
    except ValueError as exc:
        raise ValidationError("invalid_crop", f"Crop coordinates must be integers, got {spec!r}.") from exc
    if x < 0 or y < 0 or w <= 0 or h <= 0:
        raise ValidationError("invalid_crop", f"Crop requires x>=0, y>=0, w>0, h>0; got {spec!r}.")
    if x >= img_w or y >= img_h:
        raise ValidationError(
            "invalid_crop",
            f"Crop origin ({x},{y}) is outside image dimensions {img_w}x{img_h}.",
        )
    right = min(img_w, x + w)
    bottom = min(img_h, y + h)
    if right <= x or bottom <= y:
        raise ValidationError("invalid_crop", f"Crop {spec!r} produced an empty region.")
    return (x, y, right, bottom)


def parse_scales(spec: str) -> tuple[float, ...]:
    """Parse comma-separated template scale factors (e.g. '1.0' or '0.8,1.0,1.2')."""
    parts = [p.strip() for p in spec.split(",") if p.strip()]
    if not parts or len(parts) > MAX_TEMPLATE_SCALES:
        raise ValidationError(
            "invalid_scales",
            f"Specify 1 to {MAX_TEMPLATE_SCALES} scale factors (e.g. '1.0' or '0.8,1.0,1.2').",
        )
    scales: list[float] = []
    for p in parts:
        try:
            val = float(p)
        except ValueError as exc:
            raise ValidationError("invalid_scales", f"Invalid scale factor {p!r}.") from exc
        if not math.isfinite(val) or not (0.25 <= val <= 3.0):
            raise ValidationError("invalid_scales", f"Scale factor must be in 0.25..3.0, got {val}.")
        scales.append(val)
    return tuple(scales)


def _load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    try:
        return ImageFont.load_default(size=size)
    except TypeError:
        return ImageFont.load_default()


def draw_grid_overlay(
    img: Image.Image,
    step: int = 200,
    scale: float = 1.0,
    origin: tuple[int, int] = (0, 0),
) -> Image.Image:
    """Draw a coordinate grid labeled in device pixels onto a copy of `img`."""
    if not (MIN_GRID_STEP <= step <= MAX_GRID_STEP):
        raise ValidationError(
            "invalid_grid_step",
            f"--grid-step must be between {MIN_GRID_STEP} and {MAX_GRID_STEP}, got {step}.",
        )
    base = img.convert("RGBA")
    overlay = Image.new("RGBA", base.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)
    font = _load_font(max(11, int(round(13 * max(0.75, min(1.3, scale))))))

    w, h = base.size
    ox, oy = origin
    dev_right = ox + int(round(w / scale))
    dev_bottom = oy + int(round(h / scale))

    line_color = (56, 189, 248, 95)
    label_bg = (9, 13, 22, 195)
    label_fg = (125, 211, 252, 245)

    first_x = ((ox // step) + 1) * step if ox % step else ox
    for dx in range(first_x, dev_right + 1, step):
        px = int(round((dx - ox) * scale))
        if not (0 <= px < w):
            continue
        draw.line([(px, 0), (px, h)], fill=line_color, width=1)
        if dx > ox:
            lbl = str(dx)
            bbox = draw.textbbox((0, 0), lbl, font=font)
            tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
            lx = min(max(2, px + 3), max(2, w - tw - 6))
            draw.rectangle([lx - 2, 2, lx + tw + 3, th + 6], fill=label_bg)
            draw.text((lx, 3), lbl, fill=label_fg, font=font)

    first_y = ((oy // step) + 1) * step if oy % step else oy
    for dy in range(first_y, dev_bottom + 1, step):
        py = int(round((dy - oy) * scale))
        if not (0 <= py < h):
            continue
        draw.line([(0, py), (w, py)], fill=line_color, width=1)
        if dy > oy:
            lbl = str(dy)
            bbox = draw.textbbox((0, 0), lbl, font=font)
            tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
            ly = min(max(2, py + 3), max(2, h - th - 6))
            draw.rectangle([2, ly - 2, tw + 7, ly + th + 3], fill=label_bg)
            draw.text((4, ly), lbl, fill=label_fg, font=font)

    return Image.alpha_composite(base, overlay).convert("RGB")


def draw_annotations(
    img: Image.Image,
    elements: list[Element],
    scale: float = 1.0,
    origin: tuple[int, int] = (0, 0),
) -> tuple[Image.Image, list[dict[str, Any]]]:
    """Draw Set-of-Mark bounding boxes and `[ref]` badges onto a copy of `img`."""
    base = img.convert("RGBA")
    overlay = Image.new("RGBA", base.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)
    font = _load_font(max(11, int(round(13 * max(0.75, min(1.3, scale))))))

    w, h = base.size
    ox, oy = origin
    annotations: list[dict[str, Any]] = []
    ocr_idx = 0

    for elem in elements:
        if elem.bounds.empty:
            continue
        bx1_dev = elem.bounds.x
        by1_dev = elem.bounds.y
        bx2_dev = elem.bounds.x + elem.bounds.w
        by2_dev = elem.bounds.y + elem.bounds.h
        x1 = int(round((bx1_dev - ox) * scale))
        y1 = int(round((by1_dev - oy) * scale))
        x2 = int(round((bx2_dev - ox) * scale))
        y2 = int(round((by2_dev - oy) * scale))
        if x2 <= 0 or y2 <= 0 or x1 >= w or y1 >= h:
            continue
        cx1, cy1 = max(0, x1), max(0, y1)
        cx2, cy2 = min(w - 1, x2), min(h - 1, y2)
        if cx2 <= cx1 or cy2 <= cy1:
            continue

        if elem.source == "ocr":
            ocr_idx += 1
            tag = f"O{ocr_idx}"
            border = (251, 191, 36, 225)
            fill = (251, 191, 36, 30)
            badge_bg = (180, 83, 9, 235)
            badge_fg = (254, 243, 199, 255)
        else:
            tag = elem.ref or elem.role
            border = (16, 185, 129, 225) if "clickable" in elem.states else (56, 189, 248, 210)
            fill = (16, 185, 129, 24) if "clickable" in elem.states else (56, 189, 248, 20)
            badge_bg = (6, 95, 70, 235) if "clickable" in elem.states else (12, 74, 110, 235)
            badge_fg = (240, 253, 250, 255)

        draw.rectangle([cx1, cy1, cx2, cy2], fill=fill, outline=border, width=2)
        bbox = draw.textbbox((0, 0), tag, font=font)
        tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
        bx1 = min(cx1, max(0, w - tw - 8))
        by1 = max(0, cy1 - th - 5) if cy1 >= th + 5 else cy1
        draw.rectangle([bx1, by1, bx1 + tw + 6, by1 + th + 4], fill=badge_bg)
        draw.text((bx1 + 3, by1 + 1), tag, fill=badge_fg, font=font)

        annotations.append(
            {
                "tag": tag,
                "ref": elem.ref or None,
                "source": elem.source,
                "role": elem.role,
                "label": elem.label,
                "center": [elem.bounds.cx, elem.bounds.cy],
                "bounds": [bx1_dev, by1_dev, bx2_dev, by2_dev],
            }
        )

    return Image.alpha_composite(base, overlay).convert("RGB"), annotations


def _ncc_at(
    hay_bytes: bytes,
    hay_w: int,
    tpl_centered: list[float],
    tpl_norm: float,
    tpl_w: int,
    tpl_h: int,
    x: int,
    y: int,
    tpl_flat: bool,
    tpl_mean: float,
) -> float:
    """Compute exact zero-mean Normalized Cross-Correlation at `(x, y)`."""
    n = tpl_w * tpl_h
    s = 0.0
    s2 = 0.0
    dot = 0.0
    idx = 0
    for row in range(tpl_h):
        base = (y + row) * hay_w + x
        row_slice = hay_bytes[base : base + tpl_w]
        for px in row_slice:
            fpx = float(px)
            s += fpx
            s2 += fpx * fpx
            dot += fpx * tpl_centered[idx]
            idx += 1
    if tpl_flat:
        mean_h = s / n
        var_h = max(0.0, s2 / n - mean_h * mean_h)
        if var_h <= 1.0 and abs(mean_h - tpl_mean) <= 5.0:
            return 1.0
        return max(0.0, 1.0 - abs(mean_h - tpl_mean) / 255.0 - math.sqrt(var_h) / 128.0)

    var_sum = s2 - (s * s) / n
    if var_sum <= 1e-6:
        return 0.0
    return dot / (math.sqrt(var_sum) * tpl_norm)


def _sad_coarse(
    hay_bytes: bytes,
    hay_w: int,
    tpl_bytes: bytes,
    tpl_w: int,
    tpl_h: int,
    x: int,
    y: int,
) -> int:
    total = 0
    for row in range(tpl_h):
        hb = (y + row) * hay_w + x
        tb = row * tpl_w
        h_slice = hay_bytes[hb : hb + tpl_w]
        t_slice = tpl_bytes[tb : tb + tpl_w]
        for a, b in zip(h_slice, t_slice, strict=True):
            total += a - b if a >= b else b - a
    return total


def _match_single_scale(
    hay_gray: Image.Image,
    tpl_gray: Image.Image,
    top_k: int = 12,
) -> tuple[float, int, int]:
    """Coarse-to-fine NCC template search returning `(best_score, x, y)`."""
    hw, hh = hay_gray.size
    tw, th = tpl_gray.size
    if tw > hw or th > hh or tw < 2 or th < 2:
        return -1.0, 0, 0

    # Prepare full-res centered template statistics.
    tpl_bytes = tpl_gray.tobytes()
    n = tw * th
    tpl_mean = sum(tpl_bytes) / n
    tpl_centered = [px - tpl_mean for px in tpl_bytes]
    tpl_norm = math.sqrt(sum(v * v for v in tpl_centered))
    tpl_flat = tpl_norm <= 1e-6
    hay_bytes = hay_gray.tobytes()

    # Choose pyramid downscale factor for fast coarse scan.
    min_tpl = min(tw, th)
    if min_tpl >= 32 and min(hw, hh) >= 240:
        factor = 4
    elif min_tpl >= 14 and min(hw, hh) >= 120:
        factor = 2
    else:
        factor = 1

    candidates: list[tuple[int, int]] = []
    if factor > 1:
        ch_w, ch_h = max(2, hw // factor), max(2, hh // factor)
        ct_w, ct_h = max(2, tw // factor), max(2, th // factor)
        if ct_w < ch_w and ct_h < ch_h:
            ch_img = hay_gray.resize((ch_w, ch_h), Image.Resampling.BILINEAR)
            ct_img = tpl_gray.resize((ct_w, ct_h), Image.Resampling.BILINEAR)
            ch_bytes = ch_img.tobytes()
            ct_bytes = ct_img.tobytes()

            coarse_stride = 2 if (ch_w - ct_w) * (ch_h - ct_h) > 6000 else 1
            scored: list[tuple[int, int, int]] = []
            max_cy = ch_h - ct_h
            max_cx = ch_w - ct_w
            for cy in range(0, max_cy + 1, coarse_stride):
                for cx in range(0, max_cx + 1, coarse_stride):
                    sad = _sad_coarse(ch_bytes, ch_w, ct_bytes, ct_w, ct_h, cx, cy)
                    scored.append((sad, cx, cy))
            scored.sort(key=lambda item: item[0])
            # Deduplicate nearby coarse peaks so we explore distinct regions.
            picked: list[tuple[int, int]] = []
            min_sep = max(2, min(ct_w, ct_h) // 2)
            for _, cx, cy in scored:
                if all(abs(cx - px) >= min_sep or abs(cy - py) >= min_sep for px, py in picked):
                    picked.append((cx, cy))
                    if len(picked) >= top_k:
                        break
            for cx, cy in picked:
                candidates.append((cx * factor, cy * factor))

    best_score = -1.0
    best_x = 0
    best_y = 0
    max_x = hw - tw
    max_y = hh - th

    if candidates:
        radius = factor * 2
        visited: set[tuple[int, int]] = set()
        # First pass with stride 2 in neighborhood, then stride 1 around best.
        local_best: list[tuple[float, int, int]] = []
        for cx, cy in candidates:
            x0 = max(0, cx - radius)
            x1 = min(max_x, cx + radius)
            y0 = max(0, cy - radius)
            y1 = min(max_y, cy + radius)
            step = 2 if radius >= 4 else 1
            for y in range(y0, y1 + 1, step):
                for x in range(x0, x1 + 1, step):
                    if (x, y) in visited:
                        continue
                    visited.add((x, y))
                    sc = _ncc_at(hay_bytes, hw, tpl_centered, tpl_norm, tw, th, x, y, tpl_flat, tpl_mean)
                    if sc > best_score:
                        best_score, best_x, best_y = sc, x, y
                    local_best.append((sc, x, y))
        local_best.sort(key=lambda item: item[0], reverse=True)
        for _, rx, ry in local_best[:3]:
            for y in range(max(0, ry - 2), min(max_y, ry + 2) + 1):
                for x in range(max(0, rx - 2), min(max_x, rx + 2) + 1):
                    if (x, y) in visited:
                        continue
                    visited.add((x, y))
                    sc = _ncc_at(hay_bytes, hw, tpl_centered, tpl_norm, tw, th, x, y, tpl_flat, tpl_mean)
                    if sc > best_score:
                        best_score, best_x, best_y = sc, x, y
    else:
        for y in range(0, max_y + 1):
            for x in range(0, max_x + 1):
                sc = _ncc_at(hay_bytes, hw, tpl_centered, tpl_norm, tw, th, x, y, tpl_flat, tpl_mean)
                if sc > best_score:
                    best_score, best_x, best_y = sc, x, y

    return best_score, best_x, best_y


def find_template_in_image(
    haystack: Image.Image,
    template_path: Path,
    threshold: float = 0.85,
    crop: str | None = None,
    scales: tuple[float, ...] = (1.0,),
) -> dict[str, Any]:
    """Locate `template_path` inside `haystack` using pure-Pillow coarse-to-fine NCC."""
    if not template_path.exists() or not template_path.is_file():
        raise ValidationError("file_not_found", f"Template image not found: {template_path}")
    if not math.isfinite(threshold) or not (0.1 <= threshold <= 1.0):
        raise ValidationError("invalid_threshold", f"--threshold must be between 0.1 and 1.0, got {threshold}.")

    try:
        tpl_img = Image.open(template_path)
        tpl_img.load()
    except Exception as exc:
        raise ValidationError("invalid_image", f"Failed to decode template image {template_path}: {exc}") from exc

    ox, oy = 0, 0
    work_hay = haystack
    if crop is not None:
        box = parse_crop_rect(crop, haystack.size[0], haystack.size[1])
        ox, oy = box[0], box[1]
        work_hay = haystack.crop(box)

    hay_gray = work_hay.convert("L")
    tpl_base = tpl_img.convert("L")

    best_score = -1.0
    best_rect: tuple[int, int, int, int] = (0, 0, 0, 0)
    best_scale = scales[0]
    attempted = False

    for sc in scales:
        tw = max(2, int(round(tpl_base.size[0] * sc)))
        th = max(2, int(round(tpl_base.size[1] * sc)))
        if tw > hay_gray.size[0] or th > hay_gray.size[1]:
            continue
        attempted = True
        scaled_tpl = tpl_base if sc == 1.0 else tpl_base.resize((tw, th), Image.Resampling.LANCZOS)
        score, x, y = _match_single_scale(hay_gray, scaled_tpl)
        if score > best_score:
            best_score = score
            best_rect = (ox + x, oy + y, ox + x + tw, oy + y + th)
            best_scale = sc

    if not attempted:
        raise ValidationError(
            "template_too_large",
            f"Template ({tpl_base.size[0]}x{tpl_base.size[1]}) is larger than search region "
            f"({hay_gray.size[0]}x{hay_gray.size[1]}).",
        )

    found = best_score >= threshold
    x1, y1, x2, y2 = best_rect
    cx = (x1 + x2) // 2
    cy = (y1 + y2) // 2
    return {
        "found": found,
        "score": round(max(0.0, best_score), 4),
        "threshold": threshold,
        "scale": best_scale,
        "center": [cx, cy],
        "bounds": [x1, y1, x2, y2],
        "template": str(template_path),
    }
