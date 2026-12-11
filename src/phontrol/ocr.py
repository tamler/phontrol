from __future__ import annotations

import hashlib
import importlib.resources
import json
import os
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

from phontrol.errors import PhontrolError


@dataclass(frozen=True)
class OcrBox:
    text: str
    x: int
    y: int
    w: int
    h: int
    confidence: float

    @property
    def cx(self) -> int:
        return self.x + self.w // 2

    @property
    def cy(self) -> int:
        return self.y + self.h // 2

    def to_dict(self) -> dict[str, object]:
        return {
            "text": self.text,
            "x": self.x,
            "y": self.y,
            "w": self.w,
            "h": self.h,
            "cx": self.cx,
            "cy": self.cy,
            "confidence": round(self.confidence, 4),
        }


def _cache_dir() -> Path:
    xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        return Path(xdg) / "phontrol"
    return Path.home() / ".cache" / "phontrol"


def _swift_source_bytes() -> bytes:
    resource = importlib.resources.files("phontrol.swift").joinpath("phontrol_ocr.swift")
    return resource.read_bytes()


def ensure_ocr_binary(timeout: float = 60.0) -> Path:
    """Compile and cache the native macOS Vision OCR helper if needed."""
    if sys.platform != "darwin":
        raise PhontrolError("ocr_unavailable", "Native Vision OCR is only supported on macOS.")
    swiftc = shutil.which("swiftc")
    if swiftc is None:
        raise PhontrolError(
            "ocr_unavailable",
            "swiftc not found; install Xcode Command Line Tools (`xcode-select --install`).",
        )

    source_bytes = _swift_source_bytes()
    digest = hashlib.sha256(source_bytes).hexdigest()[:12]
    cache_dir = _cache_dir()
    cache_dir.mkdir(parents=True, exist_ok=True)
    binary_path = cache_dir / f"phontrol-ocr-{digest}"
    if binary_path.exists() and os.access(binary_path, os.X_OK):
        return binary_path

    with tempfile.TemporaryDirectory(dir=cache_dir, prefix="ocr-build-") as tmp_dir:
        tmp_root = Path(tmp_dir)
        src_path = tmp_root / "phontrol_ocr.swift"
        out_path = tmp_root / "phontrol-ocr"
        src_path.write_bytes(source_bytes)
        try:
            proc = subprocess.run(
                [swiftc, "-O", str(src_path), "-o", str(out_path)],
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            raise PhontrolError("ocr_compile_timeout", "Timed out compiling Vision OCR helper.") from exc
        if proc.returncode != 0:
            raise PhontrolError(
                "ocr_compile_failed",
                f"Failed to compile Vision OCR helper: {proc.stderr.strip() or proc.stdout.strip()}",
            )
        out_path.chmod(0o755)
        os.replace(out_path, binary_path)
    return binary_path


def run_ocr(image_path: Path, timeout: float = 15.0) -> list[OcrBox]:
    """Run native macOS Vision OCR on an image file and return pixel-space boxes."""
    if not image_path.exists():
        raise PhontrolError("file_not_found", f"Image file not found: {image_path}")
    binary = ensure_ocr_binary(timeout=max(timeout, 30.0))
    try:
        proc = subprocess.run(
            [str(binary), str(image_path)],
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise PhontrolError("ocr_timeout", f"Vision OCR timed out after {timeout:.1f}s.") from exc
    if proc.returncode != 0:
        raise PhontrolError(
            "ocr_failed",
            f"Vision OCR failed: {proc.stderr.strip() or proc.stdout.strip()}",
        )
    try:
        raw = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise PhontrolError("ocr_parse_failed", f"Invalid JSON from Vision OCR: {exc}") from exc
    if not isinstance(raw, list):
        raise PhontrolError("ocr_parse_failed", "Unexpected Vision OCR response shape.")
    boxes: list[OcrBox] = []
    for item in raw:
        if not isinstance(item, dict):
            continue
        boxes.append(
            OcrBox(
                text=str(item.get("text", "")),
                x=int(item.get("x", 0)),
                y=int(item.get("y", 0)),
                w=int(item.get("w", 0)),
                h=int(item.get("h", 0)),
                confidence=float(item.get("confidence", 0.0)),
            )
        )
    return boxes
