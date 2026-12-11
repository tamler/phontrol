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


def _cached_vision_binary_path() -> Path:
    digest = hashlib.sha256(_swift_source_bytes()).hexdigest()[:12]
    return _cache_dir() / f"phontrol-ocr-{digest}"


def _apple_vision_available() -> tuple[bool, str]:
    if sys.platform != "darwin":
        return False, "macOS only"
    cached = _cached_vision_binary_path()
    if cached.exists() and os.access(cached, os.X_OK):
        return True, f"cached binary ({cached.name})"
    swiftc = shutil.which("swiftc")
    if swiftc is None:
        return False, "swiftc not found (install Xcode Command Line Tools: xcode-select --install)"
    xcrun = shutil.which("xcrun")
    if xcrun is not None:
        try:
            proc = subprocess.run([xcrun, "--find", "swiftc"], capture_output=True, text=True, timeout=5.0, check=False)
        except (OSError, subprocess.TimeoutExpired):
            return False, "xcrun --find swiftc timed out or failed"
        if proc.returncode != 0:
            return False, "Xcode Command Line Tools not configured (run `xcode-select --install`)"
    return True, f"swiftc ready ({swiftc})"


def _tesseract_langs() -> list[str]:
    tess = shutil.which("tesseract")
    if tess is None:
        return []
    try:
        proc = subprocess.run(
            [tess, "--list-langs"],
            capture_output=True,
            text=True,
            timeout=5.0,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return []
    if proc.returncode != 0:
        return []
    return [line.strip() for line in proc.stdout.splitlines()[1:] if line.strip()]


def _tesseract_available() -> tuple[bool, str]:
    tess = shutil.which("tesseract")
    if tess is None:
        return False, "tesseract not found on PATH"
    langs = _tesseract_langs()
    if not langs:
        return False, "tesseract has no installed language packs (or failed --list-langs)"
    chosen = "eng" if "eng" in langs else langs[0]
    return True, f"tesseract (lang={chosen}, {len(langs)} installed)"


def detect_ocr_backend() -> dict[str, object]:
    """Return active OCR backend ('apple_vision', 'tesseract', or 'unavailable') and details."""
    vision_ok, vision_detail = _apple_vision_available()
    if vision_ok:
        return {"available": True, "backend": "apple_vision", "detail": vision_detail}
    tess_ok, tess_detail = _tesseract_available()
    if tess_ok:
        return {"available": True, "backend": "tesseract", "detail": tess_detail}
    hint = (
        "Install Xcode Command Line Tools (`xcode-select --install`) or `brew install tesseract`."
        if sys.platform == "darwin"
        else "Install Tesseract OCR (`sudo apt install tesseract-ocr` or `brew install tesseract`)."
    )
    return {
        "available": False,
        "backend": "unavailable",
        "detail": f"Vision: {vision_detail}; Tesseract: {tess_detail}. {hint}",
    }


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


def parse_tesseract_tsv(tsv_text: str) -> list[OcrBox]:
    """Group Tesseract TSV word rows (level=5) into line-level OcrBox objects (confidence 0..1)."""
    lines = tsv_text.splitlines()
    if len(lines) < 2:
        return []
    header = lines[0].split("\t")
    col = {name: idx for idx, name in enumerate(header)}
    required = (
        "level",
        "page_num",
        "block_num",
        "par_num",
        "line_num",
        "left",
        "top",
        "width",
        "height",
        "conf",
        "text",
    )
    if not all(name in col for name in required):
        return []

    grouped: dict[tuple[int, int, int, int], list[tuple[int, int, int, int, float, str]]] = {}
    for row_str in lines[1:]:
        parts = row_str.split("\t")
        if len(parts) < len(header):
            continue
        if parts[col["level"]] != "5":
            continue
        word = parts[col["text"]].strip()
        if not word:
            continue
        try:
            conf_raw = float(parts[col["conf"]])
            if conf_raw < 0:
                continue
            key = (
                int(parts[col["page_num"]]),
                int(parts[col["block_num"]]),
                int(parts[col["par_num"]]),
                int(parts[col["line_num"]]),
            )
            left = int(parts[col["left"]])
            top = int(parts[col["top"]])
            width = int(parts[col["width"]])
            height = int(parts[col["height"]])
        except ValueError:
            continue
        if width <= 0 or height <= 0:
            continue
        grouped.setdefault(key, []).append((left, top, width, height, min(100.0, conf_raw) / 100.0, word))

    boxes: list[OcrBox] = []
    for words in grouped.values():
        x1 = min(w[0] for w in words)
        y1 = min(w[1] for w in words)
        x2 = max(w[0] + w[2] for w in words)
        y2 = max(w[1] + w[3] for w in words)
        avg_conf = sum(w[4] for w in words) / len(words)
        text = " ".join(w[5] for w in words)
        boxes.append(OcrBox(text=text, x=x1, y=y1, w=max(1, x2 - x1), h=max(1, y2 - y1), confidence=avg_conf))

    boxes.sort(key=lambda b: (b.y // 12, b.x))
    return boxes


def _run_apple_vision(image_path: Path, timeout: float) -> list[OcrBox]:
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


def _run_tesseract(image_path: Path, timeout: float) -> list[OcrBox]:
    tess = shutil.which("tesseract")
    if tess is None:
        raise PhontrolError("ocr_unavailable", "tesseract binary not found on PATH.")
    langs = _tesseract_langs()
    if not langs:
        raise PhontrolError("ocr_unavailable", "tesseract has no usable language packs installed.")
    lang = "eng" if "eng" in langs else langs[0]
    try:
        proc = subprocess.run(
            [tess, str(image_path), "stdout", "-l", lang, "--psm", "6", "tsv"],
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise PhontrolError("ocr_timeout", f"Tesseract OCR timed out after {timeout:.1f}s.") from exc
    if proc.returncode != 0:
        raise PhontrolError(
            "ocr_failed",
            f"Tesseract OCR failed: {proc.stderr.strip() or proc.stdout.strip()}",
        )
    return parse_tesseract_tsv(proc.stdout)


def run_ocr_with_backend(image_path: Path, timeout: float = 15.0) -> tuple[list[OcrBox], str]:
    """Run best available local OCR backend (Apple Vision on macOS, Tesseract fallback)."""
    if not image_path.exists():
        raise PhontrolError("file_not_found", f"Image file not found: {image_path}")

    vision_ok, _ = _apple_vision_available()
    if vision_ok:
        try:
            return _run_apple_vision(image_path, timeout=timeout), "apple_vision"
        except PhontrolError as exc:
            if exc.code in ("ocr_compile_failed", "ocr_unavailable"):
                tess_ok, _ = _tesseract_available()
                if tess_ok:
                    return _run_tesseract(image_path, timeout=timeout), "tesseract"
            raise

    tess_ok, _ = _tesseract_available()
    if tess_ok:
        return _run_tesseract(image_path, timeout=timeout), "tesseract"

    info = detect_ocr_backend()
    raise PhontrolError("ocr_unavailable", str(info["detail"]))


def run_ocr(image_path: Path, timeout: float = 15.0) -> list[OcrBox]:
    """Run local OCR on an image file and return pixel-space boxes."""
    boxes, _ = run_ocr_with_backend(image_path, timeout=timeout)
    return boxes
