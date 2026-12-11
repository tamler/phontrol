from __future__ import annotations

import io
import mimetypes
import os
import re
import shlex
import struct
import time
import urllib.parse
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from PIL import Image, ImageChops, ImageStat

from phontrol.adb import AdbClient, validate_device_path
from phontrol.errors import PhontrolError, ValidationError
from phontrol.screen import Element
from phontrol.state import DeviceStateStore
from phontrol.vision import draw_annotations, draw_grid_overlay, parse_crop_rect

GALLERY_DIR = "/sdcard/DCIM/Phontrol"
RECORD_REMOTE_DIR = "/sdcard/Download"
MAX_RECORD_SECONDS = 180


@dataclass(frozen=True)
class ShotResult:
    path: Path
    device_width: int
    device_height: int
    image_width: int
    image_height: int
    scale: float
    is_blank_frame: bool
    raw: bool
    crop_box: tuple[int, int, int, int] | None = None
    grid: bool = False
    annotations: list[dict[str, Any]] | None = None

    def to_dict(self) -> dict[str, object]:
        data: dict[str, object] = {
            "path": str(self.path),
            "device_size": [self.device_width, self.device_height],
            "image_size": [self.image_width, self.image_height],
            "scale": round(self.scale, 4),
            "is_blank_frame": self.is_blank_frame,
            "raw": self.raw,
        }
        if self.crop_box is not None:
            data["crop_box"] = list(self.crop_box)
        if self.grid:
            data["grid"] = True
        if self.annotations is not None:
            data["annotations"] = self.annotations
            data["annotation_count"] = len(self.annotations)
        return data


def is_blank_image(img: Image.Image) -> bool:
    """Detect completely blank/all-black captures (mean <= 1.0 and stddev <= 0.75)."""
    gray = img.convert("L")
    stat = ImageStat.Stat(gray)
    return stat.mean[0] <= 1.0 and stat.stddev[0] <= 0.75


def frame_mean_diff(img_a: Image.Image, img_b: Image.Image) -> float:
    """Return mean absolute pixel difference (0..255) between two same-size images."""
    if img_a.size != img_b.size:
        return 255.0
    diff = ImageChops.difference(img_a.convert("RGB"), img_b.convert("RGB"))
    stat = ImageStat.Stat(diff)
    return sum(stat.mean) / 3.0


def capture_png_bytes(adb: AdbClient, serial: str, timeout: float = 12.0) -> bytes:
    raw = adb.run_bytes(["exec-out", "screencap", "-p"], serial=serial, timeout=timeout)
    if len(raw) < 24 or not raw.startswith(b"\x89PNG\r\n\x1a\n"):
        raise PhontrolError("capture_failed", "screencap returned empty or invalid PNG bytes.")
    return raw


def capture_pil_image(adb: AdbClient, serial: str, timeout: float = 12.0) -> tuple[Image.Image, bytes]:
    raw = capture_png_bytes(adb, serial, timeout=timeout)
    try:
        img = Image.open(io.BytesIO(raw))
        img.load()
    except Exception as exc:
        raise PhontrolError("capture_failed", f"Failed to decode screencap PNG: {exc}") from exc
    return img, raw


def take_screenshot(
    adb: AdbClient,
    serial: str,
    out_path: Path,
    max_dim: int = 1280,
    quality: int = 80,
    raw: bool = False,
    timeout: float = 12.0,
    crop: str | None = None,
    grid: bool = False,
    grid_step: int = 200,
    annotate_elements: list[Element] | None = None,
) -> ShotResult:
    if raw and (crop is not None or grid or annotate_elements is not None):
        raise ValidationError(
            "raw_incompatible",
            "--raw saves unmodified PNG bytes and cannot be combined with --crop, --grid, or --annotate.",
        )

    img, png_bytes = capture_pil_image(adb, serial, timeout=timeout)
    dev_w, dev_h = img.size
    blank = is_blank_image(img)
    out_path.parent.mkdir(parents=True, exist_ok=True)

    if raw:
        out_path.write_bytes(png_bytes)
        return ShotResult(
            path=out_path,
            device_width=dev_w,
            device_height=dev_h,
            image_width=dev_w,
            image_height=dev_h,
            scale=1.0,
            is_blank_frame=blank,
            raw=True,
        )

    crop_box: tuple[int, int, int, int] | None = None
    origin = (0, 0)
    work_img = img
    if crop is not None:
        crop_box = parse_crop_rect(crop, dev_w, dev_h)
        origin = (crop_box[0], crop_box[1])
        work_img = img.crop(crop_box)

    scale = 1.0
    src_w, src_h = work_img.size
    if max_dim > 0 and max(src_w, src_h) > max_dim:
        scale = max_dim / float(max(src_w, src_h))
        new_w = max(1, int(round(src_w * scale)))
        new_h = max(1, int(round(src_h * scale)))
        out_img = work_img.resize((new_w, new_h), Image.Resampling.LANCZOS)
    else:
        out_img = work_img

    if grid:
        out_img = draw_grid_overlay(out_img, step=grid_step, scale=scale, origin=origin)

    annotations: list[dict[str, Any]] | None = None
    if annotate_elements is not None:
        out_img, annotations = draw_annotations(out_img, annotate_elements, scale=scale, origin=origin)

    suffix = out_path.suffix.lower()
    if suffix in (".jpg", ".jpeg"):
        out_img.convert("RGB").save(out_path, format="JPEG", quality=quality, optimize=True)
    else:
        out_img.save(out_path, format="PNG")

    return ShotResult(
        path=out_path,
        device_width=dev_w,
        device_height=dev_h,
        image_width=out_img.size[0],
        image_height=out_img.size[1],
        scale=scale,
        is_blank_frame=blank,
        raw=False,
        crop_box=crop_box,
        grid=grid,
        annotations=annotations,
    )


def _mediastore_collection(local_path: Path) -> tuple[str, str]:
    mime, _ = mimetypes.guess_type(local_path.name)
    mime = mime or "application/octet-stream"
    if mime.startswith("image/"):
        return "content://media/external/images/media", mime
    if mime.startswith("video/"):
        return "content://media/external/video/media", mime
    if mime.startswith("audio/"):
        return "content://media/external/audio/media", mime
    return "content://media/external/file", mime


def _canonical_storage_variants(remote_path: str) -> set[str]:
    variants = {remote_path}
    if remote_path.startswith("/sdcard/"):
        variants.add("/storage/emulated/0/" + remote_path[len("/sdcard/") :])
    elif remote_path.startswith("/storage/emulated/0/"):
        variants.add("/sdcard/" + remote_path[len("/storage/emulated/0/") :])
    return variants


def _parse_mediastore_row(line: str) -> tuple[str, str, int | None, int | None] | None:
    """Parse Android `content query` row preserving commas/text inside `_data` paths."""
    m = re.search(
        r"_id=(\d+),\s*_data=(.*),\s*_size=([^,\s]+),\s*date_modified=([^\s,]+)\s*$",
        line,
    )
    if not m:
        return None
    row_id = m.group(1)
    row_path = m.group(2).strip()
    size_raw = m.group(3).strip()
    mtime_raw = m.group(4).strip()
    row_size = int(size_raw) if size_raw.isdigit() else None
    row_mtime = int(mtime_raw) if mtime_raw.isdigit() else None
    return row_id, row_path, row_size, row_mtime


def _query_mediastore_row(
    adb: AdbClient,
    serial: str,
    collection_uri: str,
    remote_path: str,
) -> tuple[str, str, int | None, int | None] | None:
    variants = _canonical_storage_variants(remote_path)
    out = adb.shell_args(
        serial,
        [
            "content",
            "query",
            "--uri",
            collection_uri,
            "--projection",
            "_id:_data:_size:date_modified",
            "--sort",
            "_id DESC",
        ],
        timeout=8.0,
        check=False,
    )
    for line in out.splitlines():
        parsed = _parse_mediastore_row(line)
        if parsed is not None and parsed[1] in variants:
            return parsed
    return None


def _query_mediastore_uri(
    adb: AdbClient,
    serial: str,
    collection_uri: str,
    remote_path: str,
    expected_size: int,
    min_mtime: int | None,
    stale_row_signature: tuple[str, int | None, int | None] | None = None,
) -> str | None:
    parsed = _query_mediastore_row(adb, serial, collection_uri, remote_path)
    if parsed is None:
        return None
    row_id, _, row_size, row_mtime = parsed
    if row_size is None or row_size != expected_size:
        return None
    if min_mtime is not None and (row_mtime is None or row_mtime < min_mtime):
        return None
    if stale_row_signature is not None and (row_id, row_size, row_mtime) == stale_row_signature:
        return None
    return f"{collection_uri}/{row_id}"


def push_media(
    adb: AdbClient,
    serial: str,
    local_path: Path,
    remote_path: str | None,
    gallery: bool,
    overwrite: bool,
    index_timeout: float = 5.0,
) -> dict[str, object]:
    if not local_path.exists() or not local_path.is_file():
        raise ValidationError("file_not_found", f"Local file not found: {local_path}")

    if gallery:
        target = remote_path or f"{GALLERY_DIR}/{local_path.name}"
    else:
        if not remote_path:
            raise ValidationError("missing_remote", "Remote path is required unless --gallery is set.")
        target = remote_path
    validate_device_path(target)

    if gallery and not overwrite:
        exists_proc = adb.shell_raw(serial, f"test -e {shlex.quote(target)} && echo YES || echo NO", timeout=6.0)
        if exists_proc.stdout.strip() == "YES":
            raise ValidationError(
                "file_exists",
                f"Remote file already exists: {target}. Pass --overwrite to replace it.",
            )

    collection_uri, mime = _mediastore_collection(local_path)
    pre_push_sec: int | None = None
    stale_sig: tuple[str, int | None, int | None] | None = None
    if gallery and overwrite:
        ts_raw = adb.shell_args(serial, ["date", "+%s"], timeout=5.0, check=True).strip()
        if not ts_raw.isdigit():
            raise PhontrolError(
                "device_clock_unavailable",
                f"Could not read device epoch timestamp before gallery overwrite (got {ts_raw!r}).",
            )
        pre_push_sec = int(ts_raw)
        existing_row = _query_mediastore_row(adb, serial, collection_uri, target)
        if existing_row is not None:
            stale_sig = (existing_row[0], existing_row[2], existing_row[3])
            if existing_row[3] is not None and pre_push_sec <= existing_row[3]:
                # Ensure filesystem mtime advances past the previous MediaStore second.
                time.sleep(1.05)
                pre_push_sec = existing_row[3] + 1

    local_size = local_path.stat().st_size
    adb.push_file(serial, local_path, target)
    if gallery and overwrite:
        # `adb push` preserves the host file's historical mtime; stamp current device time
        # so MediaStore's `date_modified` reflects this overwrite rather than an old local mtime.
        adb.shell_args(serial, ["touch", target], timeout=6.0, check=False)

    result: dict[str, object] = {
        "local_path": str(local_path),
        "remote_path": target,
        "bytes": local_size,
        "gallery": gallery,
    }
    if not gallery:
        return result

    encoded_path = urllib.parse.quote(target, safe="/")
    file_uri = f"file://{encoded_path}"
    adb.shell_args(
        serial,
        ["am", "broadcast", "-a", "android.intent.action.MEDIA_SCANNER_SCAN_FILE", "-d", file_uri],
        timeout=8.0,
        check=False,
    )

    deadline = time.monotonic() + index_timeout
    media_uri: str | None = None
    while time.monotonic() < deadline:
        media_uri = _query_mediastore_uri(
            adb=adb,
            serial=serial,
            collection_uri=collection_uri,
            remote_path=target,
            expected_size=local_size,
            min_mtime=pre_push_sec,
            stale_row_signature=stale_sig,
        )
        if media_uri is not None:
            break
        time.sleep(0.25)

    result["mime"] = mime
    result["media_uri"] = media_uri
    if media_uri is None:
        raise PhontrolError(
            "mediastore_index_timeout",
            f"Pushed {target}, but MediaStore did not index it within {index_timeout:.1f}s.",
        )
    return result


# --- Durable Screen Recording Lifecycle ---


def _moov_has_valid_children(fh: Any, start: int, end: int) -> bool:
    """Verify `moov` contains framed ISO BMFF child boxes including `mvhd` or `trak`."""
    pos = start
    seen_meta_child = False
    count = 0
    while pos + 8 <= end:
        fh.seek(pos)
        hdr = fh.read(8)
        if len(hdr) < 8:
            return False
        csize, ctype = struct.unpack(">I4s", hdr)
        if not all(0x20 <= b <= 0x7E for b in ctype):
            return False
        hlen = 8
        if csize == 1:
            ext = fh.read(8)
            if len(ext) < 8:
                return False
            csize = struct.unpack(">Q", ext)[0]
            hlen = 16
        elif csize == 0:
            csize = end - pos
        if csize < hlen or pos + csize > end:
            return False
        if ctype in (b"mvhd", b"trak"):
            seen_meta_child = True
        pos += csize
        count += 1
        if count > 512:
            return False
    return pos == end and seen_meta_child


def has_valid_mp4_boxes(path: Path) -> bool:
    """Parse top-level ISO BMFF box headers and verify valid `ftyp`, `moov` (with mvhd/trak), and `mdat`."""
    if not path.exists():
        return False
    file_size = path.stat().st_size
    if file_size < 32:
        return False
    seen_ftyp = False
    seen_moov = False
    seen_mdat = False
    offset = 0
    box_index = 0
    with path.open("rb") as fh:
        while offset + 8 <= file_size:
            fh.seek(offset)
            header = fh.read(8)
            if len(header) < 8:
                return False
            box_size, box_type = struct.unpack(">I4s", header)
            if not all(0x20 <= b <= 0x7E for b in box_type):
                return False
            header_len = 8
            if box_size == 1:
                ext = fh.read(8)
                if len(ext) < 8:
                    return False
                box_size = struct.unpack(">Q", ext)[0]
                header_len = 16
            elif box_size == 0:
                box_size = file_size - offset
            if box_size < header_len or offset + box_size > file_size:
                return False
            if box_index == 0 and box_type != b"ftyp":
                return False
            if box_type == b"ftyp":
                if box_size - header_len < 8:
                    return False
                brand = fh.read(4)
                if len(brand) < 4 or not all(0x20 <= b <= 0x7E for b in brand):
                    return False
                seen_ftyp = True
            elif box_type == b"moov":
                if not _moov_has_valid_children(fh, offset + header_len, offset + box_size):
                    return False
                seen_moov = True
            elif box_type == b"mdat" and box_size - header_len > 0:
                seen_mdat = True
            offset += box_size
            box_index += 1
            if box_index > 1024:
                return False
    return offset == file_size and seen_ftyp and seen_moov and seen_mdat


def _is_recorder_pid_alive(adb: AdbClient, serial: str, pid: int, remote_path: str) -> bool:
    cmd = (
        f"test -r /proc/{pid}/cmdline && "
        f"grep -aq -- screenrecord /proc/{pid}/cmdline && "
        f"grep -aq -- {shlex.quote(remote_path)} /proc/{pid}/cmdline && "
        "echo ALIVE || echo DEAD"
    )
    return adb.shell_raw(serial, cmd, timeout=6.0).stdout.strip() == "ALIVE"


def _remote_file_exists(adb: AdbClient, serial: str, remote_path: str) -> bool:
    out = adb.shell_raw(
        serial, f"test -s {shlex.quote(remote_path)} && echo YES || echo NO", timeout=6.0
    ).stdout.strip()
    return out == "YES"


def record_status(adb: AdbClient, serial: str, store: DeviceStateStore) -> dict[str, Any]:
    rec = store.load_record()
    if rec is None:
        return {"status": "idle"}

    pid = int(rec.get("pid", 0) or 0)
    remote_path = str(rec.get("remote_path", ""))
    status = str(rec.get("status", "unknown"))
    elapsed = round(max(0.0, time.time() - float(rec.get("started_at", time.time()))), 2)

    if status == "committed_local":
        return {**rec, "elapsed_sec": elapsed}

    alive = pid > 0 and bool(remote_path) and _is_recorder_pid_alive(adb, serial, pid, remote_path)
    if alive:
        return {**rec, "status": "running", "elapsed_sec": elapsed}

    if remote_path and _remote_file_exists(adb, serial, remote_path):
        return {**rec, "status": "exited_unpulled", "elapsed_sec": elapsed}

    return {**rec, "status": "stale_or_failed", "elapsed_sec": elapsed}


def record_start(
    adb: AdbClient,
    serial: str,
    store: DeviceStateStore,
    local_out: Path,
    time_limit: int = MAX_RECORD_SECONDS,
    bit_rate: int = 4_000_000,
    size: str | None = None,
    overwrite: bool = False,
) -> dict[str, Any]:
    if not (1 <= time_limit <= MAX_RECORD_SECONDS):
        raise ValidationError(
            "invalid_time_limit",
            f"--time-limit must be between 1 and {MAX_RECORD_SECONDS} seconds (Android screenrecord cap).",
        )
    if size and not re.match(r"^\d+x\d+$", size):
        raise ValidationError("invalid_size", f"Invalid recording --size {size!r}; expected WxH.")
    if local_out.exists() and not overwrite:
        raise ValidationError(
            "file_exists",
            f"Local output file already exists: {local_out}. Pass --overwrite to replace it.",
        )

    existing = record_status(adb, serial, store)
    if existing["status"] in ("running", "exited_unpulled", "starting"):
        raise PhontrolError(
            "record_active",
            f"Existing recording in state {existing['status']!r} ({existing.get('remote_path')}). "
            "Run `phontrol record stop` to pull it or `phontrol record discard` to abandon it.",
        )
    if existing["status"] == "committed_local":
        committed_path = Path(str(existing.get("local_out", ""))).resolve()
        if not committed_path.is_file() or not has_valid_mp4_boxes(committed_path):
            raise PhontrolError(
                "record_missing_local",
                f"Previous committed recording is missing or invalid at {committed_path}; "
                "run `phontrol record stop` to re-verify or `phontrol record discard` to abandon the remote copy.",
            )
        old_remote = str(existing.get("remote_path", ""))
        if old_remote:
            adb.shell_args(serial, ["rm", "-f", old_remote], timeout=8.0, check=True)
        store.clear_record()
    elif existing["status"] == "stale_or_failed":
        store.clear_record()

    rec_id = uuid.uuid4().hex[:12]
    remote_path = f"{RECORD_REMOTE_DIR}/.phontrol-rec-{rec_id}.mp4"
    journal: dict[str, Any] = {
        "status": "starting",
        "rec_id": rec_id,
        "pid": 0,
        "remote_path": remote_path,
        "local_out": str(local_out.resolve()),
        "overwrite": overwrite,
        "time_limit": time_limit,
        "started_at": time.time(),
    }
    store.save_record(journal)

    sr_args = ["screenrecord", "--time-limit", str(time_limit), "--bit-rate", str(bit_rate)]
    if size:
        sr_args.extend(["--size", size])
    sr_args.append(remote_path)
    sr_cmd = " ".join(shlex.quote(a) for a in sr_args)
    pid_file = f"{remote_path}.pid"
    inner = f"echo $$ > {shlex.quote(pid_file)}; exec {sr_cmd}"
    launch_cmd = (
        f"mkdir -p {shlex.quote(RECORD_REMOTE_DIR)} && "
        f"rm -f {shlex.quote(pid_file)} && "
        f"(setsid sh -c {shlex.quote(inner)} </dev/null >/dev/null 2>&1 &)"
    )
    adb.run(["shell", "-n", launch_cmd], serial=serial, timeout=10.0)
    pid = 0
    pid_deadline = time.monotonic() + 3.0
    while time.monotonic() < pid_deadline:
        raw_pid = adb.shell_args(serial, ["cat", pid_file], timeout=4.0, check=False).strip()
        if raw_pid.isdigit():
            pid = int(raw_pid)
            break
        time.sleep(0.1)
    adb.shell_args(serial, ["rm", "-f", pid_file], timeout=4.0, check=False)
    if pid <= 0:
        journal["status"] = "failed"
        store.save_record(journal)
        raise PhontrolError(
            "record_start_failed",
            "Could not capture screenrecord PID after detached launch.",
        )
    journal["pid"] = pid
    store.save_record(journal)

    time.sleep(0.35)
    if not _is_recorder_pid_alive(adb, serial, pid, remote_path):
        if _remote_file_exists(adb, serial, remote_path):
            journal["status"] = "exited_unpulled"
            store.save_record(journal)
        else:
            journal["status"] = "failed"
            store.save_record(journal)
            raise PhontrolError("record_start_failed", "screenrecord exited immediately after launch.")
    else:
        journal["status"] = "running"
        store.save_record(journal)

    return journal


def record_stop(
    adb: AdbClient,
    serial: str,
    store: DeviceStateStore,
    out_override: Path | None = None,
    overwrite: bool = False,
) -> dict[str, Any]:
    rec = store.load_record()
    if rec is None:
        raise PhontrolError("no_active_recording", "No recording in progress for this device.")

    pid = int(rec.get("pid", 0) or 0)
    remote_path = str(rec.get("remote_path", ""))
    target_out = (out_override or Path(str(rec["local_out"]))).resolve()
    allow_overwrite = overwrite or bool(rec.get("overwrite", False))

    if rec.get("status") == "committed_local":
        committed_path = Path(str(rec["local_out"])).resolve()
        if out_override is not None and out_override.resolve() != committed_path:
            raise ValidationError(
                "record_already_committed",
                f"Recording was already saved to {committed_path}; cannot redirect to {out_override.resolve()}.",
            )
        if not committed_path.is_file() or not has_valid_mp4_boxes(committed_path):
            raise PhontrolError(
                "record_missing_local",
                f"Committed local recording is missing or invalid MP4 at {committed_path}.",
            )
        remote_cleaned = True
        if remote_path:
            try:
                adb.shell_args(serial, ["rm", "-f", remote_path], timeout=8.0, check=True)
            except PhontrolError:
                remote_cleaned = False
        if remote_cleaned:
            store.clear_record()
        return {
            "path": str(committed_path),
            "bytes": committed_path.stat().st_size,
            "status": "completed",
            "remote_cleaned": remote_cleaned,
        }

    if target_out.exists() and not allow_overwrite:
        raise ValidationError(
            "file_exists",
            f"Local output file already exists: {target_out}. Pass --overwrite or --out <new_path>.",
        )

    if pid > 0 and remote_path:
        stop_cmd = (
            f"if test -r /proc/{pid}/cmdline && "
            f"grep -aq -- screenrecord /proc/{pid}/cmdline && "
            f"grep -aq -- {shlex.quote(remote_path)} /proc/{pid}/cmdline; then "
            f"kill -INT {pid}; fi"
        )
        adb.shell_raw(serial, stop_cmd, timeout=8.0)

        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            if not _is_recorder_pid_alive(adb, serial, pid, remote_path):
                break
            time.sleep(0.2)
        time.sleep(0.3)

    if not remote_path or not _remote_file_exists(adb, serial, remote_path):
        raise PhontrolError(
            "record_missing_remote",
            f"Remote recording file missing or empty: {remote_path}. Run `phontrol record discard` to clear state.",
        )

    target_out.parent.mkdir(parents=True, exist_ok=True)
    part_path = target_out.parent / f".{target_out.name}.{os.getpid()}.part"
    try:
        adb.pull_file(serial, remote_path, part_path, timeout=120.0)
        if not has_valid_mp4_boxes(part_path):
            raise PhontrolError(
                "record_invalid_mp4",
                f"Pulled recording failed MP4 box validation (ftyp/moov): {part_path}",
            )
        os.replace(part_path, target_out)
    finally:
        if part_path.exists():
            part_path.unlink(missing_ok=True)

    rec["status"] = "committed_local"
    rec["local_out"] = str(target_out)
    store.save_record(rec)

    remote_cleaned = True
    try:
        adb.shell_args(serial, ["rm", "-f", remote_path], timeout=8.0, check=True)
    except PhontrolError:
        remote_cleaned = False
    if remote_cleaned:
        store.clear_record()

    return {
        "path": str(target_out),
        "bytes": target_out.stat().st_size,
        "remote_cleaned": remote_cleaned,
        "status": "completed",
    }


def record_discard(adb: AdbClient, serial: str, store: DeviceStateStore) -> dict[str, Any]:
    rec = store.load_record()
    if rec is None:
        return {"discarded": False, "status": "idle"}
    pid = int(rec.get("pid", 0) or 0)
    remote_path = str(rec.get("remote_path", ""))
    if pid > 0 and remote_path:
        cmd = (
            f"if test -r /proc/{pid}/cmdline && "
            f"grep -aq -- screenrecord /proc/{pid}/cmdline && "
            f"grep -aq -- {shlex.quote(remote_path)} /proc/{pid}/cmdline; then "
            f"kill -INT {pid}; fi"
        )
        adb.shell_raw(serial, cmd, timeout=8.0)
        time.sleep(0.3)
    if remote_path:
        adb.shell_args(serial, ["rm", "-f", remote_path], timeout=8.0, check=False)
    store.clear_record()
    return {"discarded": True, "remote_path": remote_path}
