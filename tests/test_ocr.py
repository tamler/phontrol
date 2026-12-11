from __future__ import annotations

import sys
from pathlib import Path

import pytest
from PIL import Image, ImageDraw, ImageFont

from phontrol.ocr import run_ocr


@pytest.mark.skipif(sys.platform != "darwin", reason="Native Vision OCR requires macOS")
def test_live_macos_vision_ocr_accuracy_and_centroid(tmp_path: Path) -> None:
    img = Image.new("RGB", (600, 300), color=(255, 255, 255))
    draw = ImageDraw.Draw(img)
    font = ImageFont.load_default(size=42)
    text = "PLAY GAME"
    bbox = draw.textbbox((0, 0), text, font=font)
    tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
    tx = (600 - tw) // 2
    ty = (300 - th) // 2
    draw.text((tx, ty), text, fill=(0, 0, 0), font=font)
    rendered = draw.textbbox((tx, ty), text, font=font)
    expected_cx = (rendered[0] + rendered[2]) // 2
    expected_cy = (rendered[1] + rendered[3]) // 2

    img_path = tmp_path / "game_btn.png"
    img.save(img_path, format="PNG")

    boxes = run_ocr(img_path)
    match = next((b for b in boxes if "PLAY" in b.text.upper() and "GAME" in b.text.upper()), None)
    assert match is not None, f"Expected 'PLAY GAME' in OCR boxes, got: {boxes}"
    assert abs(match.cx - expected_cx) <= 8, f"cx={match.cx} expected={expected_cx}"
    assert abs(match.cy - expected_cy) <= 8, f"cy={match.cy} expected={expected_cy}"
