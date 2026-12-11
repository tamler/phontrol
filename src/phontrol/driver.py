from __future__ import annotations

import base64
import contextlib
import io
import os
import re
import tempfile
import time
from pathlib import Path
from typing import Any

from PIL import Image

from phontrol.adb import AdbClient, ResolvedDevice, quote_shell_args, validate_package_name
from phontrol.errors import PhontrolError, StaleRefError, ValidationError, WaitTimeoutError
from phontrol.media import ShotResult, capture_pil_image, frame_mean_diff, is_blank_image, take_screenshot
from phontrol.ocr import OcrBox, run_ocr
from phontrol.screen import (
    Element,
    Rect,
    ScreenSnapshot,
    assign_refs,
    compute_diff_lines,
    compute_view_lines,
    ocr_boxes_to_elements,
    parse_hierarchy_xml,
    render_full_text,
)
from phontrol.state import DeviceStateStore
from phontrol.vision import find_template_in_image, parse_crop_rect

U2_IME_ID = "com.github.uiautomator2/.AdbKeyboard"
REF_RE = re.compile(r"^(\d+)\.(\d+)$")
COORD_RE = re.compile(r"^(-?\d+),(-?\d+)$")
KEY_MAP = {
    "home": "KEYCODE_HOME",
    "back": "KEYCODE_BACK",
    "enter": "KEYCODE_ENTER",
    "recents": "KEYCODE_APP_SWITCH",
    "power": "KEYCODE_POWER",
    "volup": "KEYCODE_VOLUME_UP",
    "voldown": "KEYCODE_VOLUME_DOWN",
    "tab": "KEYCODE_TAB",
    "del": "KEYCODE_DEL",
    "esc": "KEYCODE_ESCAPE",
    "menu": "KEYCODE_MENU",
}
SPARSE_TREE_OCR_THRESHOLD = 5
STRICT_BOUNDS_TOLERANCE_PX = 40


def parse_target(raw: str) -> tuple[str, tuple[int, int] | str]:
    """Parse `<epoch>.<n>` ref or `x,y` coordinate target."""
    cleaned = raw.strip()
    m_coord = COORD_RE.match(cleaned)
    if m_coord:
        return "coord", (int(m_coord.group(1)), int(m_coord.group(2)))
    if REF_RE.match(cleaned):
        return "ref", cleaned
    raise ValidationError(
        "invalid_target",
        f"Invalid target {raw!r}; expected `<epoch>.<n>` ref (e.g. 1.4) or `x,y` coordinates.",
    )


def parse_coord(raw: str) -> tuple[int, int]:
    m = COORD_RE.match(raw.strip())
    if not m:
        raise ValidationError("invalid_coord", f"Invalid coordinates {raw!r}; expected `x,y`.")
    return int(m.group(1)), int(m.group(2))


def is_printable_ascii(text: str) -> bool:
    return all(0x20 <= ord(ch) <= 0x7E for ch in text)


def _encode_adb_input_text(text: str) -> str:
    # adb `input text` interprets `%s` as space and requires escaping shell-safe tokens already handled by shlex.
    return text.replace(" ", "%s")


def _parse_broadcast_result(output: str) -> tuple[int | None, str]:
    m_code = re.search(r"result=(-?\d+)", output)
    m_data = re.search(r'data="([^"]*)"', output)
    return (int(m_code.group(1)) if m_code else None), (m_data.group(1) if m_data else "")


class PhoneDriver:
    """High-level Android driver combining ADB + uiautomator2 bound to one endpoint."""

    def __init__(
        self,
        adb: AdbClient,
        device: ResolvedDevice,
        store: DeviceStateStore,
    ) -> None:
        self.adb = adb
        self.device = device
        self.store = store
        self._u2_device: Any | None = None

    def _get_u2(self) -> Any:
        if self._u2_device is None:
            # Align lower-priority env vars with our resolved endpoint before importing adbutils,
            # whose module init parses ANDROID_ADB_SERVER_PORT eagerly.
            os.environ["ANDROID_ADB_SERVER_HOST"] = self.device.endpoint.host
            os.environ["ANDROID_ADB_SERVER_PORT"] = str(self.device.endpoint.port)
            import adbutils
            import uiautomator2 as u2

            client = adbutils.AdbClient(
                host=self.device.endpoint.host,
                port=self.device.endpoint.port,
            )
            adb_dev = client.device(serial=self.device.serial)
            self._u2_device = u2.connect(adb_dev)
        return self._u2_device

    def dump_hierarchy_xml(self, timeout: float = 10.0) -> str:
        """Fetch live Android UI hierarchy XML via uiautomator2 (fallback to adb uiautomator)."""
        if timeout <= 0:
            raise PhontrolError("adb_timeout", "No time remaining for UI hierarchy dump.")
        deadline = time.monotonic() + timeout
        try:
            dev = self._get_u2()
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise PhontrolError("adb_timeout", "Timed out before UI hierarchy dump.")
            call_timeout = min(rem, 10.0)
            if hasattr(dev, "jsonrpc_call"):
                xml_text = dev.jsonrpc_call("dumpWindowHierarchy", [False, 50], timeout=call_timeout)
            else:
                xml_text = dev.dump_hierarchy(compressed=False, pretty=False)
            if isinstance(xml_text, str) and "<hierarchy" in xml_text:
                return xml_text
        except PhontrolError:
            raise
        except Exception:
            pass
        # Fallback: remove stale dump file first and enforce remaining deadline across every step.
        remote_xml = "/sdcard/.phontrol-window.xml"
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise PhontrolError("adb_timeout", "Timed out before fallback UI hierarchy dump.")
        rm_proc = self.adb.run(
            ["shell", quote_shell_args(["rm", "-f", remote_xml])],
            serial=self.device.serial,
            timeout=min(rem, 3.0),
            check=False,
        )
        if rm_proc.returncode != 0:
            return ""
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise PhontrolError("adb_timeout", "Timed out before uiautomator dump.")
        dump_proc = self.adb.run(
            ["shell", quote_shell_args(["uiautomator", "dump", remote_xml])],
            serial=self.device.serial,
            timeout=rem,
            check=False,
        )
        if dump_proc.returncode != 0 or remote_xml not in dump_proc.stdout:
            return ""
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise PhontrolError("adb_timeout", "Timed out before reading uiautomator dump.")
        cat_proc = self.adb.run(
            ["shell", quote_shell_args(["cat", remote_xml])],
            serial=self.device.serial,
            timeout=min(rem, 5.0),
            check=False,
        )
        if cat_proc.returncode != 0:
            return ""
        return cat_proc.stdout

    def _capture_snapshot_once(
        self,
        ocr_mode: str,
        timeout: float = 15.0,
    ) -> tuple[ScreenSnapshot, Image.Image | None, bytes | None]:
        before = self.adb.screen_meta(self.device.serial, timeout=min(timeout, 6.0))
        xml_text = self.dump_hierarchy_xml(timeout=min(timeout, 8.0))
        xml_rot, xml_pkg, elements, password_rects = parse_hierarchy_xml(xml_text)

        app_pkg = str(before["app_pkg"]) or xml_pkg
        width = int(before["width"])
        height = int(before["height"])
        rotation = int(before["rotation"]) if before["width"] else xml_rot

        need_ocr = ocr_mode == "on" or (ocr_mode == "auto" and len(elements) < SPARSE_TREE_OCR_THRESHOLD)

        pil_img: Image.Image | None = None
        png_bytes: bytes | None = None
        ocr_elems: list[Element] = []
        if need_ocr:
            pil_img, png_bytes = capture_pil_image(self.adb, self.device.serial, timeout=min(timeout, 10.0))
            if width == 0 or height == 0:
                width, height = pil_img.size
            with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as tmp:
                tmp.write(png_bytes)
                tmp_path = Path(tmp.name)
            try:
                boxes: list[OcrBox] = run_ocr(tmp_path, timeout=min(timeout, 12.0))
            finally:
                tmp_path.unlink(missing_ok=True)
            ocr_elems = ocr_boxes_to_elements(boxes, password_rects)

        after = self.adb.screen_meta(self.device.serial, timeout=min(timeout, 6.0))
        consistent = (
            before["app_pkg"] == after["app_pkg"]
            and before["rotation"] == after["rotation"]
            and before["width"] == after["width"]
            and before["height"] == after["height"]
        )
        if pil_img is not None and width > 0 and height > 0 and pil_img.size != (width, height):
            consistent = False

        snap = ScreenSnapshot(
            width=width,
            height=height,
            app_pkg=app_pkg,
            focus_window=str(before["focus_window"]),
            rotation=rotation,
            awake=bool(before["awake"]),
            locked=bool(before["locked"]),
            elements=elements,
            ocr_elements=ocr_elems,
            capture_uncertain=not consistent,
        )
        return snap, pil_img, png_bytes

    def capture_screen(
        self,
        diff: bool = False,
        session: str = "default",
        ocr_mode: str = "off",
        max_elements: int | None = 120,
        max_ocr: int | None = 80,
        strict_capture: bool = False,
        shot_path: Path | None = None,
        timeout: float = 20.0,
    ) -> dict[str, Any]:
        snap, pil_img, png_bytes = self._capture_snapshot_once(ocr_mode=ocr_mode, timeout=timeout)
        if snap.capture_uncertain:
            snap, pil_img, png_bytes = self._capture_snapshot_once(ocr_mode=ocr_mode, timeout=timeout)
        if snap.capture_uncertain and strict_capture:
            raise PhontrolError(
                "capture_uncertain",
                "Display state or orientation changed mid-capture across two attempts.",
            )

        if shot_path is not None:
            if png_bytes is None:
                pil_img, png_bytes = capture_pil_image(self.adb, self.device.serial, timeout=10.0)
            shot_path.parent.mkdir(parents=True, exist_ok=True)
            assert pil_img is not None
            if shot_path.suffix.lower() in (".jpg", ".jpeg"):
                pil_img.convert("RGB").save(shot_path, format="JPEG", quality=80, optimize=True)
            else:
                shot_path.write_bytes(png_bytes)

        state = self.store.load_refs()
        state.gen += 1
        state.next_ref = assign_refs(
            elements=snap.elements,
            app_pkg=snap.app_pkg,
            rotation=snap.rotation,
            epoch=state.epoch,
            gen=state.gen,
            next_ref=state.next_ref,
            ref_map=state.ref_map,
        )
        self.store.update_ref_details(state, snap, snap.elements)

        shown_tree, shown_ocr, tree_trunc, ocr_trunc = compute_view_lines(
            snap, max_elements=max_elements, max_ocr=max_ocr
        )
        truncated = tree_trunc or ocr_trunc
        ocr_enabled = ocr_mode == "on" or (ocr_mode == "auto" and bool(snap.ocr_elements))

        prev_baseline = state.sessions.get(session)
        if diff:
            mode, diff_lines = compute_diff_lines(
                prev_baseline=prev_baseline,
                snapshot=snap,
                epoch=state.epoch,
                gen=state.gen,
                shown_tree=shown_tree,
                shown_ocr=shown_ocr,
                ocr_enabled=ocr_enabled,
                max_elements=max_elements,
                truncated=truncated,
            )
        else:
            mode, diff_lines = "full", []

        self.store.save_session_baseline(
            state=state,
            session=session,
            snapshot=snap,
            shown_tree=shown_tree,
            shown_ocr=shown_ocr,
            ocr_enabled=ocr_enabled,
            max_elements=max_elements,
            truncated=truncated,
        )
        self.store.save_refs(state)

        if mode == "no_change":
            rendered = f"no change (gen={state.gen} app={snap.app_pkg or 'unknown'})"
        elif mode == "diff":
            rendered = f"diff gen={state.gen} app={snap.app_pkg or 'unknown'}\n" + "\n".join(diff_lines)
        else:
            rendered = render_full_text(snap, state.gen, shown_tree, shown_ocr, tree_trunc, ocr_trunc)

        return {
            "mode": mode,
            "epoch": state.epoch,
            "gen": state.gen,
            "session": session,
            "app_pkg": snap.app_pkg,
            "focus_window": snap.focus_window,
            "width": snap.width,
            "height": snap.height,
            "rotation": snap.rotation,
            "awake": snap.awake,
            "locked": snap.locked,
            "ocr_used": bool(snap.ocr_elements),
            "capture_uncertain": snap.capture_uncertain,
            "truncated": truncated,
            "total_elements": len(snap.elements),
            "total_ocr": len(snap.ocr_elements),
            "elements": [e.to_dict() for e in shown_tree],
            "ocr": [e.to_dict() for e in shown_ocr],
            "diff_lines": diff_lines,
            "rendered": rendered,
            "shot_path": str(shot_path) if shot_path else None,
        }

    def resolve_and_verify_ref(
        self,
        ref: str,
        verify: bool = True,
        strict_bounds: bool = False,
    ) -> tuple[int, int, dict[str, Any]]:
        """Resolve an epoch-scoped ref and fail closed if stale or ambiguous."""
        m = REF_RE.match(ref)
        if not m:
            raise ValidationError("invalid_ref", f"Invalid ref format: {ref!r}")
        ref_epoch = int(m.group(1))
        state = self.store.load_refs()
        if ref_epoch != state.epoch:
            raise StaleRefError(
                f"Ref {ref} belongs to epoch {ref_epoch}, current epoch is {state.epoch}. Run `phontrol screen`."
            )
        detail = state.ref_details.get(ref)
        if detail is None or detail.get("device_key") != self.device.device_key:
            raise StaleRefError(f"Ref {ref} not found in device state. Run `phontrol screen`.")

        stored_bounds = Rect.from_dict(detail["bounds"])
        if not verify:
            return stored_bounds.cx, stored_bounds.cy, detail

        live_snap, _, _ = self._capture_snapshot_once(ocr_mode="off", timeout=10.0)
        if live_snap.capture_uncertain:
            raise StaleRefError(f"Ref {ref} could not be verified: display changed mid-capture.")
        if live_snap.app_pkg != detail["app_pkg"]:
            raise StaleRefError(
                f"Ref {ref} is stale: foreground app changed from {detail['app_pkg']!r} to {live_snap.app_pkg!r}."
            )
        if detail.get("focus_window") and live_snap.focus_window and live_snap.focus_window != detail["focus_window"]:
            raise StaleRefError(
                f"Ref {ref} is stale: focus window changed from "
                f"{detail['focus_window']!r} to {live_snap.focus_window!r}."
            )
        if live_snap.rotation != detail["rotation"]:
            raise StaleRefError(
                f"Ref {ref} is stale: rotation changed from {detail['rotation']} to {live_snap.rotation}."
            )

        # Assign dup_index and track identical sibling counts to reject shifted duplicates.
        dup_counts: dict[str, int] = {}
        by_base: dict[str, list[Element]] = {}
        matches: list[Element] = []
        target_key = detail["identity_key"]
        target_base = "\x00".join(
            [
                str(detail["app_pkg"]),
                str(detail["rotation"]),
                str(detail["role"]),
                str(detail["label"]),
                str(detail["resource_id"]),
                str(detail["path"]),
            ]
        )
        for elem in live_snap.elements:
            base = "\x00".join(
                [
                    live_snap.app_pkg,
                    str(live_snap.rotation),
                    elem.role,
                    elem.label,
                    elem.resource_id,
                    elem.path,
                ]
            )
            idx = dup_counts.get(base, 0)
            dup_counts[base] = idx + 1
            elem.dup_index = idx
            by_base.setdefault(base, []).append(elem)
            if elem.identity_key(live_snap.app_pkg, live_snap.rotation) == target_key:
                matches.append(elem)

        expected_sib_count = int(detail.get("dup_count", 1))
        live_sib_count = len(by_base.get(target_base, []))
        if live_sib_count != expected_sib_count:
            raise StaleRefError(
                f"Ref {ref} is ambiguous/stale: identical sibling count changed from "
                f"{expected_sib_count} to {live_sib_count}. Run `phontrol screen`."
            )

        if len(matches) == 0:
            raise StaleRefError(
                f"Ref {ref} ({detail['role']} {detail['label']!r}) is no longer present on screen. "
                "Run `phontrol screen`."
            )
        if len(matches) > 1:
            raise StaleRefError(f"Ref {ref} matched {len(matches)} live elements (ambiguous). Run `phontrol screen`.")

        live_elem = matches[0]
        if "disabled" in live_elem.states:
            raise StaleRefError(f"Ref {ref} is currently disabled.")
        if strict_bounds:
            dx = abs(live_elem.bounds.cx - stored_bounds.cx)
            dy = abs(live_elem.bounds.cy - stored_bounds.cy)
            if dx > STRICT_BOUNDS_TOLERANCE_PX or dy > STRICT_BOUNDS_TOLERANCE_PX:
                raise StaleRefError(
                    f"Ref {ref} moved by ({dx},{dy})px (exceeds --strict-bounds {STRICT_BOUNDS_TOLERANCE_PX}px)."
                )
        return live_elem.bounds.cx, live_elem.bounds.cy, detail

    def tap(
        self,
        target: str,
        long_ms: int | None = None,
        double: bool = False,
        verify: bool = True,
        strict_bounds: bool = False,
    ) -> dict[str, Any]:
        kind, parsed = parse_target(target)
        if kind == "ref":
            assert isinstance(parsed, str)
            x, y, _ = self.resolve_and_verify_ref(parsed, verify=verify, strict_bounds=strict_bounds)
        else:
            assert isinstance(parsed, tuple)
            x, y = parsed

        if long_ms is not None:
            if long_ms < 50:
                raise ValidationError("invalid_duration", "--long must be >= 50 ms.")
            self.adb.shell_args(self.device.serial, ["input", "swipe", str(x), str(y), str(x), str(y), str(long_ms)])
        elif double:
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])
            time.sleep(0.08)
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])
        else:
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])
        return {"target": target, "x": x, "y": y, "long_ms": long_ms, "double": double}

    def hold(
        self,
        target: str,
        duration_ms: int = 1000,
        verify: bool = True,
        strict_bounds: bool = False,
    ) -> dict[str, Any]:
        """Press and hold a `[ref]` or `x,y` coordinate for `duration_ms` milliseconds."""
        if duration_ms < 50:
            raise ValidationError("invalid_duration", "--ms must be >= 50.")
        res = self.tap(target=target, long_ms=duration_ms, verify=verify, strict_bounds=strict_bounds)
        res["duration_ms"] = duration_ms
        return res

    def capture_shot(
        self,
        out_path: Path,
        max_dim: int = 1280,
        quality: int = 80,
        raw: bool = False,
        annotate: bool = False,
        use_ocr: bool = False,
        grid: bool = False,
        grid_step: int = 200,
        crop: str | None = None,
    ) -> ShotResult:
        """Capture a screenshot with optional Set-of-Mark annotations, coordinate grid, and crop."""
        if raw and (annotate or grid or crop is not None):
            raise ValidationError(
                "raw_incompatible",
                "--raw saves unmodified PNG bytes and cannot be combined with --crop, --grid, or --annotate.",
            )
        annotate_elements: list[Element] | None = None
        if annotate:
            screen_data = self.capture_screen(
                diff=False,
                ocr_mode="on" if use_ocr else "off",
                max_elements=120,
            )
            annotate_elements = []
            for raw_elem in (*screen_data["elements"], *screen_data["ocr"]):
                b = raw_elem["bounds"]
                annotate_elements.append(
                    Element(
                        role=str(raw_elem["role"]),
                        label=str(raw_elem["label"]),
                        bounds=Rect.from_dict(b),
                        states=[str(s) for s in raw_elem.get("states", ())],
                        source=str(raw_elem.get("source", "tree")),
                        resource_id=str(raw_elem.get("resource_id", "")),
                        ref=str(raw_elem.get("ref") or ""),
                    )
                )
        return take_screenshot(
            self.adb,
            self.device.serial,
            out_path=out_path,
            max_dim=max_dim,
            quality=quality,
            raw=raw,
            crop=crop,
            grid=grid,
            grid_step=grid_step,
            annotate_elements=annotate_elements,
        )

    def find_image(
        self,
        template_path: Path,
        threshold: float = 0.85,
        crop: str | None = None,
        scales: tuple[float, ...] = (1.0,),
        tap: bool = False,
        long_ms: int | None = None,
    ) -> dict[str, Any]:
        """Find a local PNG/JPG icon/template on the current screen and optionally tap it."""
        if long_ms is not None and long_ms < 50:
            raise ValidationError("invalid_duration", "--long must be >= 50 ms.")
        if not template_path.exists() or not template_path.is_file():
            raise ValidationError("file_not_found", f"Template image not found: {template_path}")

        img, _ = capture_pil_image(self.adb, self.device.serial, timeout=12.0)
        res = find_template_in_image(
            haystack=img,
            template_path=template_path,
            threshold=threshold,
            crop=crop,
            scales=scales,
        )
        tapped = False
        if tap and res["found"]:
            cx, cy = int(res["center"][0]), int(res["center"][1])
            if long_ms is not None:
                self.adb.shell_args(
                    self.device.serial,
                    ["input", "swipe", str(cx), str(cy), str(cx), str(cy), str(long_ms)],
                )
            else:
                self.adb.shell_args(self.device.serial, ["input", "tap", str(cx), str(cy)])
            tapped = True
        res["tapped"] = tapped
        return res

    def swipe(self, start: str, end: str, duration_ms: int = 300) -> dict[str, Any]:
        x1, y1 = parse_coord(start)
        x2, y2 = parse_coord(end)
        if duration_ms < 10:
            raise ValidationError("invalid_duration", "Swipe duration must be >= 10 ms.")
        self.adb.shell_args(
            self.device.serial,
            ["input", "swipe", str(x1), str(y1), str(x2), str(y2), str(duration_ms)],
        )
        return {"start": [x1, y1], "end": [x2, y2], "duration_ms": duration_ms}

    def scroll(self, direction: str, distance: float = 0.6, duration_ms: int = 350) -> dict[str, Any]:
        if not (0.1 <= distance <= 0.9):
            raise ValidationError("invalid_distance", "--distance must be between 0.1 and 0.9.")
        meta = self.adb.screen_meta(self.device.serial)
        w = int(meta["width"]) or 720
        h = int(meta["height"]) or 1560
        cx, cy = w // 2, h // 2
        dx = int(w * distance / 2)
        dy = int(h * distance / 2)
        mapping = {
            "down": ((cx, cy + dy), (cx, cy - dy)),
            "up": ((cx, cy - dy), (cx, cy + dy)),
            "right": ((cx + dx, cy), (cx - dx, cy)),
            "left": ((cx - dx, cy), (cx + dx, cy)),
        }
        if direction not in mapping:
            raise ValidationError("invalid_direction", f"Invalid scroll direction: {direction!r}")
        (x1, y1), (x2, y2) = mapping[direction]
        self.adb.shell_args(
            self.device.serial,
            ["input", "swipe", str(x1), str(y1), str(x2), str(y2), str(duration_ms)],
        )
        return {
            "direction": direction,
            "start": [x1, y1],
            "end": [x2, y2],
            "duration_ms": duration_ms,
        }

    def tap_text(
        self,
        query: str,
        exact: bool = False,
        ocr_mode: str = "off",
        index: int | None = None,
        long_ms: int | None = None,
        double: bool = False,
    ) -> dict[str, Any]:
        """Find text in live UI tree (and optional OCR), fail closed if ambiguous, and tap."""
        needle = query.strip()
        if not needle:
            raise ValidationError("invalid_query", "Text query cannot be empty.")
        if index is not None and index < 0:
            raise ValidationError("invalid_index", "--index must be >= 0.")

        def _matches(label: str) -> bool:
            if exact:
                return label.strip().lower() == needle.lower()
            return needle.lower() in label.lower()

        initial_ocr = "on" if ocr_mode == "on" else "off"
        snap, _, _ = self._capture_snapshot_once(ocr_mode=initial_ocr, timeout=15.0)
        if snap.capture_uncertain:
            raise PhontrolError("capture_uncertain", "Display changed mid-capture during tap-text.")

        def _collect_candidates(s: ScreenSnapshot) -> list[Element]:
            disabled_rects = [e.bounds for e in s.elements if "disabled" in e.states and not e.bounds.empty]
            tree_hits = [
                e for e in s.elements if not e.bounds.empty and "disabled" not in e.states and _matches(e.label)
            ]
            ocr_hits: list[Element] = []
            for oelem in s.ocr_elements:
                if oelem.bounds.empty or not _matches(oelem.label):
                    continue
                if any(oelem.bounds.intersects(t.bounds) for t in tree_hits):
                    continue
                if any(oelem.bounds.intersects(drect) for drect in disabled_rects):
                    continue
                ocr_hits.append(oelem)
            combined = [*tree_hits, *ocr_hits]
            combined.sort(key=lambda e: (e.bounds.cy // 16, e.bounds.cx, 0 if e.source == "tree" else 1))
            return combined

        candidates = _collect_candidates(snap)
        if not candidates and ocr_mode == "fallback":
            snap, _, _ = self._capture_snapshot_once(ocr_mode="on", timeout=15.0)
            if snap.capture_uncertain:
                raise PhontrolError("capture_uncertain", "Display changed mid-capture during tap-text OCR fallback.")
            candidates = _collect_candidates(snap)

        if not candidates:
            raise ValidationError("not_found", f"No enabled element matched text {query!r}.")

        if len(candidates) > 1 and index is None:
            summary = "; ".join(
                f"[{i}] ({c.source}) {c.label!r} @{c.bounds.cx},{c.bounds.cy}" for i, c in enumerate(candidates[:10])
            )
            raise ValidationError(
                "ambiguous_match",
                f"Matched {len(candidates)} elements for {query!r}. Re-run with --index N: {summary}",
            )

        chosen_idx = 0 if index is None else index
        if chosen_idx >= len(candidates):
            raise ValidationError(
                "invalid_index",
                f"--index {chosen_idx} out of range (matched {len(candidates)} elements).",
            )
        chosen = candidates[chosen_idx]

        after = self.adb.screen_meta(self.device.serial, timeout=5.0)
        if (
            after["app_pkg"] != snap.app_pkg
            or after["rotation"] != snap.rotation
            or (snap.focus_window and after["focus_window"] and after["focus_window"] != snap.focus_window)
        ):
            raise StaleRefError("Display context changed between text match and tap; zero input sent.")

        x, y = chosen.bounds.cx, chosen.bounds.cy
        if long_ms is not None:
            if long_ms < 50:
                raise ValidationError("invalid_duration", "--long must be >= 50 ms.")
            self.adb.shell_args(self.device.serial, ["input", "swipe", str(x), str(y), str(x), str(y), str(long_ms)])
        elif double:
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])
            time.sleep(0.08)
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])
        else:
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])

        return {
            "query": query,
            "matched_label": chosen.label,
            "source": chosen.source,
            "index": chosen_idx,
            "total_matches": len(candidates),
            "x": x,
            "y": y,
        }

    def read_list(
        self,
        direction: str = "down",
        max_screens: int = 5,
        max_items: int = 200,
        distance: float = 0.6,
        settle_ms: int = 450,
    ) -> dict[str, Any]:
        """Scroll a list container and collect deduplicated items using page-overlap alignment."""
        if direction not in ("down", "up"):
            raise ValidationError("invalid_direction", "read-list --direction must be 'down' or 'up'.")
        if not (1 <= max_screens <= 20):
            raise ValidationError("invalid_max_screens", "--max-screens must be between 1 and 20.")
        if not (1 <= max_items <= 1000):
            raise ValidationError("invalid_max_items", "--max-items must be between 1 and 1000.")
        if not (0.1 <= distance <= 0.9):
            raise ValidationError("invalid_distance", "--distance must be between 0.1 and 0.9.")

        collected: list[str] = []
        pages_read = 0
        start_pkg: str | None = None
        start_rot: int | None = None
        prev_page: list[str] | None = None
        stopped_reason = "max_screens"
        truncated = False

        for page_idx in range(max_screens):
            snap, _, _ = self._capture_snapshot_once(ocr_mode="off", timeout=12.0)
            if snap.capture_uncertain:
                snap, _, _ = self._capture_snapshot_once(ocr_mode="off", timeout=12.0)
            if snap.capture_uncertain:
                stopped_reason = "capture_uncertain"
                break
            if start_pkg is None:
                start_pkg = snap.app_pkg
                start_rot = snap.rotation
            elif snap.app_pkg != start_pkg or snap.rotation != start_rot:
                stopped_reason = "app_changed"
                break

            pages_read += 1
            scrollables = [e.bounds for e in snap.elements if "scrollable" in e.states and not e.bounds.empty]
            target_box = max(scrollables, key=lambda r: r.w * r.h) if scrollables else None

            if target_box is not None:
                # Scope labels to elements whose center lies inside the target scrollable container.
                page_labels = [
                    e.label
                    for e in snap.elements
                    if e.label
                    and e.source == "tree"
                    and not e.bounds.empty
                    and target_box.x < e.bounds.cx < target_box.x + target_box.w
                    and target_box.y < e.bounds.cy < target_box.y + target_box.h
                ]
            else:
                page_labels = [e.label for e in snap.elements if e.label and e.source == "tree"]

            if prev_page is None:
                new_items = page_labels
                insert_front = False
            else:
                if page_labels == prev_page:
                    stopped_reason = "no_progress"
                    break
                max_ov = min(len(prev_page), len(page_labels))
                overlap = 0
                if direction == "down":
                    for k in range(max_ov, 0, -1):
                        if prev_page[-k:] == page_labels[:k]:
                            overlap = k
                            break
                    new_items = page_labels[overlap:]
                    insert_front = False
                else:
                    # Scrolling up exposes earlier items above prev_page's prefix.
                    for k in range(max_ov, 0, -1):
                        if page_labels[-k:] == prev_page[:k]:
                            overlap = k
                            break
                    new_items = page_labels[: len(page_labels) - overlap]
                    insert_front = True
                if not new_items:
                    stopped_reason = "no_progress"
                    break

            if insert_front:
                room = max_items - len(collected)
                if room <= 0:
                    truncated = True
                    stopped_reason = "max_items"
                    break
                if len(new_items) > room:
                    collected = [*new_items[-room:], *collected]
                    truncated = True
                    stopped_reason = "max_items"
                    break
                collected = [*new_items, *collected]
            else:
                for item in new_items:
                    if len(collected) >= max_items:
                        truncated = True
                        stopped_reason = "max_items"
                        break
                    collected.append(item)
                if truncated:
                    break
            if len(collected) >= max_items:
                truncated = True
                stopped_reason = "max_items"
                break

            prev_page = page_labels
            if page_idx + 1 >= max_screens:
                break

            pre_meta = self.adb.screen_meta(self.device.serial, timeout=5.0)
            if str(pre_meta["app_pkg"]) != start_pkg or int(pre_meta["rotation"]) != start_rot:
                stopped_reason = "app_changed"
                break

            if target_box is not None:
                cx = target_box.cx
                y_top = target_box.y + int(target_box.h * (0.5 - distance / 2))
                y_bot = target_box.y + int(target_box.h * (0.5 + distance / 2))
            else:
                w = snap.width or 720
                h = snap.height or 1560
                cx = w // 2
                y_top = int(h * (0.5 - distance / 2))
                y_bot = int(h * (0.5 + distance / 2))

            if direction == "down":
                self.adb.shell_args(
                    self.device.serial, ["input", "swipe", str(cx), str(y_bot), str(cx), str(y_top), "350"]
                )
            else:
                self.adb.shell_args(
                    self.device.serial, ["input", "swipe", str(cx), str(y_top), str(cx), str(y_bot), "350"]
                )
            if settle_ms > 0:
                time.sleep(settle_ms / 1000.0)

        return {
            "app_pkg": start_pkg or "",
            "direction": direction,
            "pages_read": pages_read,
            "count": len(collected),
            "truncated": truncated,
            "stopped_reason": stopped_reason,
            "items": collected,
        }

    def rotate(self, mode: str) -> dict[str, Any]:
        """Set device rotation (relative to natural display orientation) with readback."""
        fixed_map = {
            "0": "0",
            "portrait": "0",
            "90": "1",
            "landscape": "1",
            "180": "2",
            "reverse-portrait": "2",
            "270": "3",
            "reverse-landscape": "3",
        }
        cleaned = mode.strip().lower()
        if cleaned != "auto" and cleaned not in fixed_map:
            raise ValidationError(
                "invalid_rotation",
                f"Invalid rotation {mode!r}. Use auto, portrait, landscape, "
                "reverse-portrait, reverse-landscape, or 0/90/180/270.",
            )

        user = self._current_android_user()
        prev_accel = self.adb.shell_args(
            self.device.serial, ["settings", "--user", user, "get", "system", "accelerometer_rotation"], check=False
        ).strip()
        prev_rot = self.adb.shell_args(
            self.device.serial, ["settings", "--user", user, "get", "system", "user_rotation"], check=False
        ).strip()

        if cleaned == "auto":
            self.adb.shell_args(
                self.device.serial, ["settings", "--user", user, "put", "system", "accelerometer_rotation", "1"]
            )
            cur_accel = self.adb.shell_args(
                self.device.serial, ["settings", "--user", user, "get", "system", "accelerometer_rotation"]
            ).strip()
            if cur_accel != "1":
                raise PhontrolError("rotate_failed", f"Expected accelerometer_rotation=1, read back {cur_accel!r}.")
            return {
                "mode": "auto",
                "user": user,
                "previous": {"accelerometer_rotation": prev_accel, "user_rotation": prev_rot},
                "current": {"accelerometer_rotation": cur_accel, "user_rotation": prev_rot},
            }

        target_rot = fixed_map[cleaned]
        self.adb.shell_args(
            self.device.serial, ["settings", "--user", user, "put", "system", "user_rotation", target_rot]
        )
        self.adb.shell_args(
            self.device.serial, ["settings", "--user", user, "put", "system", "accelerometer_rotation", "0"]
        )
        cur_accel = self.adb.shell_args(
            self.device.serial, ["settings", "--user", user, "get", "system", "accelerometer_rotation"]
        ).strip()
        cur_rot = self.adb.shell_args(
            self.device.serial, ["settings", "--user", user, "get", "system", "user_rotation"]
        ).strip()
        if cur_accel != "0" or cur_rot != target_rot:
            raise PhontrolError(
                "rotate_failed",
                f"Rotation readback mismatch (accel={cur_accel!r}, user_rotation={cur_rot!r}, "
                f"expected 0/{target_rot}).",
            )
        return {
            "mode": cleaned,
            "user": user,
            "note": "user_rotation values (0..3) are relative to the device natural display orientation.",
            "previous": {"accelerometer_rotation": prev_accel, "user_rotation": prev_rot},
            "current": {"accelerometer_rotation": cur_accel, "user_rotation": cur_rot},
        }

    def set_theme(self, mode: str) -> dict[str, Any]:
        """Switch Android UI night mode (light, dark, auto) and verify readback."""
        mode_map = {"light": "no", "dark": "yes", "auto": "auto"}
        cleaned = mode.strip().lower()
        if cleaned not in mode_map:
            raise ValidationError("invalid_theme", f"Invalid theme {mode!r}; expected light, dark, or auto.")
        arg = mode_map[cleaned]
        self.adb.shell_args(self.device.serial, ["cmd", "uimode", "night", arg])
        readback = self.adb.shell_args(self.device.serial, ["cmd", "uimode", "night"]).strip()
        expected_token = f"Night mode: {arg}"
        if expected_token.lower() not in readback.lower():
            raise PhontrolError(
                "theme_mismatch",
                f"Requested theme {cleaned!r} ({expected_token}), got readback {readback!r}.",
            )
        return {"theme": cleaned, "night_mode": arg, "readback": readback}

    def clipboard_get(self) -> dict[str, Any]:
        """Read Android clipboard via uiautomator2 helper (distinguishes empty string from unavailable)."""
        try:
            dev = self._get_u2()
            val = dev.clipboard
        except Exception as exc:
            raise PhontrolError("clipboard_unavailable", f"Failed to read clipboard: {exc}") from exc
        if val is None:
            raise PhontrolError(
                "clipboard_unavailable",
                "Android returned null clipboard (Android 10+ restricts background clipboard reads "
                "without focus/IME privilege).",
            )
        return {"text": str(val), "chars": len(str(val))}

    def clipboard_set(self, text: str) -> dict[str, Any]:
        """Write text to Android clipboard via uiautomator2 helper."""
        try:
            dev = self._get_u2()
            dev.set_clipboard(text)
        except Exception as exc:
            raise PhontrolError("clipboard_unavailable", f"Failed to set clipboard: {exc}") from exc
        return {"set": True, "chars": len(text)}

    def press_key(self, key: str) -> dict[str, str]:
        cleaned = key.strip()
        keycode = KEY_MAP.get(cleaned.lower())
        if keycode is None:
            if re.match(r"^(?:KEYCODE_[A-Z0-9_]+|\d+)$", cleaned):
                keycode = cleaned
            else:
                raise ValidationError(
                    "invalid_key",
                    f"Unknown key {key!r}. Use one of {', '.join(sorted(KEY_MAP))} or KEYCODE_*.",
                )
        self.adb.shell_args(self.device.serial, ["input", "keyevent", keycode])
        return {"key": cleaned, "keycode": keycode}

    # --- Direct, Clipboard-Free AdbKeyboard Unicode/Emoji Typing ---

    def _current_android_user(self) -> str:
        out = self.adb.shell_args(self.device.serial, ["am", "get-current-user"], check=False).strip()
        return out if out.isdigit() else "0"

    def _get_default_ime(self, user: str) -> str:
        return self.adb.shell_args(
            self.device.serial,
            ["settings", "--user", user, "get", "secure", "default_input_method"],
            check=False,
        ).strip()

    def _set_default_ime(self, user: str, ime_id: str) -> None:
        self.adb.shell_args(self.device.serial, ["ime", "enable", "--user", user, ime_id], check=False)
        self.adb.shell_args(self.device.serial, ["ime", "set", "--user", user, ime_id], check=False)
        self.adb.shell_args(
            self.device.serial,
            ["settings", "--user", user, "put", "secure", "default_input_method", ime_id],
        )

    def _ime_installed(self, user: str) -> bool:
        out = self.adb.shell_args(self.device.serial, ["ime", "list", "-a", "-s", "--user", user], check=False)
        return U2_IME_ID in {line.strip() for line in out.splitlines()}

    def _ensure_u2_ime_installed(self, user: str) -> bool:
        if self._ime_installed(user):
            return True
        try:
            dev = self._get_u2()
            # Suppress uiautomator2/adbutils install progress chatter so --json stdout stays pure.
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                dev.set_input_ime(True)
        except Exception:
            return False
        return self._ime_installed(user)

    def _one_shot_ime_broadcast(self, action: str, extras: dict[str, str] | None = None, timeout: float = 8.0) -> None:
        args = ["am", "broadcast", "-a", action]
        for k, v in (extras or {}).items():
            args.extend(["--es", k, v])
        try:
            out = self.adb.shell_args(self.device.serial, args, timeout=timeout)
        except PhontrolError as exc:
            raise PhontrolError(
                "input_uncertain",
                f"IME broadcast {action} failed or timed out after dispatch (not retried): {exc.message}",
            ) from exc
        code, data = _parse_broadcast_result(out)
        if code != -1:
            raise PhontrolError(
                "input_uncertain",
                f"IME broadcast {action} was not acknowledged (result={code}, data={data!r}).",
            )

    def restore_ime(self) -> dict[str, Any]:
        backup = self.store.load_ime()
        if backup is None:
            return {"restored": False, "reason": "no_backup"}
        user = str(backup.get("user", "0"))
        prev_ime = str(backup.get("previous_ime", ""))
        current = self._get_default_ime(user)
        if not current:
            raise PhontrolError("ime_restore_failed", "Could not read current default_input_method.")
        if current != U2_IME_ID:
            self.store.clear_ime()
            return {"restored": False, "reason": "user_changed_ime", "current_ime": current}
        if prev_ime and prev_ime != "null":
            self._set_default_ime(user, prev_ime)
            confirmed = self._get_default_ime(user)
            if confirmed != prev_ime:
                raise PhontrolError(
                    "ime_restore_failed",
                    f"Failed to restore IME to {prev_ime!r}; current is {confirmed!r}.",
                )
        else:
            self.adb.shell_args(self.device.serial, ["ime", "disable", "--user", user, U2_IME_ID], check=True)
            self.adb.shell_args(
                self.device.serial,
                ["settings", "--user", user, "delete", "secure", "default_input_method"],
                check=True,
            )
            confirmed = self.adb.shell_args(
                self.device.serial,
                ["settings", "--user", user, "get", "secure", "default_input_method"],
                check=True,
            ).strip()
            if not confirmed or confirmed == U2_IME_ID:
                raise PhontrolError(
                    "ime_restore_failed",
                    f"Failed to verify cleared default_input_method (got {confirmed!r}).",
                )
        self.store.clear_ime()
        return {"restored": True, "previous_ime": prev_ime, "user": user}

    def type_text(
        self,
        text: str,
        ref: str | None = None,
        clear: bool = False,
        enter: bool = False,
        verify: bool = True,
        allow_ascii_fallback: bool = False,
    ) -> dict[str, Any]:
        # Always resolve & focus target ref FIRST before choosing primary or fallback input path.
        focused_ref_coords: tuple[int, int] | None = None
        if ref is not None:
            x, y, _ = self.resolve_and_verify_ref(ref, verify=verify)
            self.adb.shell_args(self.device.serial, ["input", "tap", str(x), str(y)])
            focused_ref_coords = (x, y)
            time.sleep(0.25)

        user = self._current_android_user()
        prev_ime = self._get_default_ime(user)
        # Persist durable backup BEFORE any operation (including u2 IME provisioning) that can mutate IME.
        if prev_ime and prev_ime != U2_IME_ID and self.store.load_ime() is None:
            self.store.save_ime({"user": user, "previous_ime": prev_ime, "active_ime": U2_IME_ID})

        if not self._ensure_u2_ime_installed(user):
            with contextlib.suppress(PhontrolError):
                self.restore_ime()
            if allow_ascii_fallback and is_printable_ascii(text):
                if clear:
                    self.adb.shell_args(self.device.serial, ["input", "keyevent", "KEYCODE_MOVE_END"])
                    self.adb.shell_args(self.device.serial, ["input", "keyevent", "--longpress", "KEYCODE_DEL"])
                self.adb.shell_args(self.device.serial, ["input", "text", _encode_adb_input_text(text)])
                if enter:
                    self.adb.shell_args(self.device.serial, ["input", "keyevent", "KEYCODE_ENTER"])
                return {
                    "method": "adb_ascii_fallback",
                    "chars": len(text),
                    "ref": ref,
                    "enter": enter,
                }
            raise PhontrolError(
                "ime_unavailable",
                f"{U2_IME_ID} is not available for clipboard-safe Unicode input.",
            )

        primary_err: Exception | None = None
        restore_err_msg: str | None = None
        try:
            if self._get_default_ime(user) != U2_IME_ID:
                self._set_default_ime(user, U2_IME_ID)
                deadline = time.monotonic() + 4.0
                while time.monotonic() < deadline:
                    if self._get_default_ime(user) == U2_IME_ID:
                        break
                    time.sleep(0.1)
                if self._get_default_ime(user) != U2_IME_ID:
                    raise PhontrolError("ime_setup_failed", f"Could not activate {U2_IME_ID}.")
                if focused_ref_coords is None:
                    # If caller relied on an already-focused EditText, re-tap it so Android binds AdbKeyboard.
                    try:
                        live_xml = self.dump_hierarchy_xml(timeout=5.0)
                        _, _, live_elems, _ = parse_hierarchy_xml(live_xml)
                        focused_input = next(
                            (e for e in live_elems if "focused" in e.states and "editable" in e.states),
                            None,
                        )
                        if focused_input is not None and not focused_input.bounds.empty:
                            focused_ref_coords = (focused_input.bounds.cx, focused_input.bounds.cy)
                    except Exception:
                        pass
                if focused_ref_coords is not None:
                    # Re-tap after IME switch so Android binds the new IME to the intended EditText.
                    self.adb.shell_args(
                        self.device.serial,
                        ["input", "tap", str(focused_ref_coords[0]), str(focused_ref_coords[1])],
                    )
                    time.sleep(0.35)

            if clear:
                self._one_shot_ime_broadcast("ADB_KEYBOARD_CLEAR_TEXT")
            b64 = base64.b64encode(text.encode("utf-8")).decode("ascii")
            self._one_shot_ime_broadcast("ADB_KEYBOARD_INPUT_TEXT", {"text": b64})
            if enter:
                self.adb.shell_args(self.device.serial, ["input", "keyevent", "KEYCODE_ENTER"])
        except Exception as exc:
            primary_err = exc
            raise
        finally:
            try:
                self.restore_ime()
            except PhontrolError as rerr:
                if primary_err is None:
                    restore_err_msg = rerr.message

        if restore_err_msg is not None:
            raise PhontrolError(
                "ime_restore_failed",
                f"Text was typed, but IME restoration failed (run `phontrol ime restore`): {restore_err_msg}",
            )

        return {
            "method": "adb_keyboard_b64",
            "chars": len(text),
            "ref": ref,
            "clear": clear,
            "enter": enter,
        }

    # --- App Lifecycle ---

    def app_install(self, apk_path: Path, replace: bool = True, grant: bool = True) -> dict[str, Any]:
        if not apk_path.exists() or not apk_path.is_file():
            raise ValidationError("file_not_found", f"APK not found: {apk_path}")
        args = ["install"]
        if replace:
            args.append("-r")
        if grant:
            args.append("-g")
        args.append(str(apk_path))
        out = self.adb.run(args, serial=self.device.serial, timeout=120.0).stdout.strip()
        return {"apk": str(apk_path), "output": out}

    def app_uninstall(self, pkg: str) -> dict[str, str]:
        validate_package_name(pkg)
        out = self.adb.run(["uninstall", pkg], serial=self.device.serial, timeout=30.0).stdout.strip()
        return {"package": pkg, "output": out}

    def app_launch(self, pkg: str) -> dict[str, str]:
        validate_package_name(pkg)
        resolved = self.adb.shell_args(
            self.device.serial,
            ["cmd", "package", "resolve-activity", "--brief", pkg],
            check=False,
        ).strip()
        component = ""
        for line in reversed(resolved.splitlines()):
            if "/" in line and not line.startswith("priority"):
                component = line.strip()
                break
        if component:
            out = self.adb.shell_args(self.device.serial, ["am", "start", "-n", component])
        else:
            out = self.adb.shell_args(
                self.device.serial,
                ["monkey", "-p", pkg, "-c", "android.intent.category.LAUNCHER", "1"],
            )
        return {"package": pkg, "component": component, "output": out.strip()}

    def app_stop(self, pkg: str) -> dict[str, str]:
        validate_package_name(pkg)
        self.adb.shell_args(self.device.serial, ["am", "force-stop", pkg])
        return {"package": pkg, "stopped": "true"}

    def app_clear(self, pkg: str) -> dict[str, str]:
        validate_package_name(pkg)
        out = self.adb.shell_args(self.device.serial, ["pm", "clear", pkg]).strip()
        return {"package": pkg, "output": out}

    def app_list(self, third_party: bool = False) -> list[str]:
        args = ["pm", "list", "packages"]
        if third_party:
            args.append("-3")
        out = self.adb.shell_args(self.device.serial, args)
        pkgs = [line[len("package:") :].strip() for line in out.splitlines() if line.startswith("package:")]
        return sorted(pkgs)

    # --- Observable Wait ---

    def wait_for(
        self,
        text: str | None = None,
        gone: str | None = None,
        pkg: str | None = None,
        settle: bool = False,
        stable_frame: bool = False,
        change: bool = False,
        crop: str | None = None,
        use_ocr: bool = False,
        allow_blank: bool = False,
        samples: int = 3,
        threshold: float = 1.5,
        interval: float = 0.3,
        timeout: float = 30.0,
        deadline: float | None = None,
    ) -> dict[str, Any]:
        if not any([text, gone, pkg, settle, stable_frame, change]):
            raise ValidationError(
                "missing_predicate",
                "Specify at least one wait predicate: --text, --gone, --pkg, --settle, --stable-frame, or --change.",
            )
        if change and stable_frame:
            raise ValidationError(
                "conflicting_predicates",
                "--change and --stable-frame cannot be combined in the same wait.",
            )
        if pkg:
            validate_package_name(pkg)
        if samples < 1:
            raise ValidationError("invalid_samples", "--samples must be >= 1.")
        if crop is not None:
            # Validate crop syntax up front before entering poll loop.
            parse_crop_rect(crop, 100_000, 100_000)

        mono_deadline = deadline if deadline is not None else (time.monotonic() + timeout)
        started = time.monotonic()
        required_streak = samples if (settle or stable_frame) else 1
        streak = 0
        prev_tree_sig: tuple[str, ...] | None = None
        prev_frame: Image.Image | None = None
        baseline_frame: Image.Image | None = None
        last_state: dict[str, object] = {}

        if change:
            # Capture visual baseline immediately so combined predicates (e.g. --text + --change)
            # detect changes relative to when `wait` started, not after --text already rendered.
            init_rem = mono_deadline - time.monotonic()
            if init_rem > 0:
                try:
                    init_frame, _ = capture_pil_image(self.adb, self.device.serial, timeout=min(init_rem, 8.0))
                    if crop is not None:
                        init_box = parse_crop_rect(crop, init_frame.size[0], init_frame.size[1])
                        init_frame = init_frame.crop(init_box)
                    if allow_blank or not is_blank_image(init_frame):
                        baseline_frame = init_frame
                except ValidationError:
                    raise
                except PhontrolError as exc:
                    last_state["last_error"] = exc.code

        while True:
            remaining = mono_deadline - time.monotonic()
            if remaining <= 0:
                raise WaitTimeoutError(
                    f"Wait timed out after {time.monotonic() - started:.1f}s.",
                    last_state=last_state,
                )
            call_cap = min(remaining, 8.0)

            try:
                meta = self.adb.screen_meta(self.device.serial, timeout=call_cap)
                last_state = {"app_pkg": meta["app_pkg"], "streak": streak}
                predicates_ok = True

                if pkg and str(meta["app_pkg"]) != pkg:
                    predicates_ok = False

                need_tree = bool(text or gone or settle)
                curr_tree_sig: tuple[str, ...] | None = None
                searchable_texts: list[str] = []
                pw_rects: list[Rect] = []
                got_any_source = False

                if need_tree:
                    xml_rem = mono_deadline - time.monotonic()
                    if xml_rem <= 0:
                        continue
                    xml_raw = self.dump_hierarchy_xml(timeout=min(xml_rem, 8.0))
                    _, _, elems, pw_rects = parse_hierarchy_xml(xml_raw)
                    if elems:
                        got_any_source = True
                        searchable_texts.extend(e.label for e in elems if e.label)
                        curr_tree_sig = tuple(e.render_line() for e in elems)
                    elif settle:
                        predicates_ok = False
                        streak = 0
                        prev_tree_sig = None
                        last_state["last_error"] = "empty_ui_tree"

                    if use_ocr and (text or gone):
                        ocr_rem = mono_deadline - time.monotonic()
                        if ocr_rem <= 0:
                            continue
                        _, png_bytes = capture_pil_image(self.adb, self.device.serial, timeout=min(ocr_rem, 8.0))
                        with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as tmp:
                            tmp.write(png_bytes)
                            tmp_path = Path(tmp.name)
                        try:
                            boxes = run_ocr(tmp_path, timeout=min(ocr_rem, 8.0))
                        finally:
                            tmp_path.unlink(missing_ok=True)
                        got_any_source = True
                        ocr_elems = ocr_boxes_to_elements(boxes, pw_rects)
                        searchable_texts.extend(e.label for e in ocr_elems if e.label)

                    if not got_any_source and (text or gone):
                        predicates_ok = False
                        streak = 0
                        prev_tree_sig = None
                        last_state["last_error"] = "empty_ui_tree"

                if predicates_ok and text is not None:
                    needle = text.lower()
                    if not any(needle in s.lower() for s in searchable_texts):
                        predicates_ok = False

                if predicates_ok and gone is not None:
                    needle = gone.lower()
                    if any(needle in s.lower() for s in searchable_texts):
                        predicates_ok = False

                if predicates_ok and settle:
                    if prev_tree_sig is not None and curr_tree_sig == prev_tree_sig:
                        pass
                    else:
                        streak = 0
                    prev_tree_sig = curr_tree_sig

                if predicates_ok and (stable_frame or change):
                    frame_rem = mono_deadline - time.monotonic()
                    if frame_rem <= 0:
                        continue
                    curr_frame, _ = capture_pil_image(self.adb, self.device.serial, timeout=min(frame_rem, 8.0))
                    if crop is not None:
                        crop_box = parse_crop_rect(crop, curr_frame.size[0], curr_frame.size[1])
                        curr_frame = curr_frame.crop(crop_box)
                    if not allow_blank and is_blank_image(curr_frame):
                        predicates_ok = False
                        streak = 0
                        prev_frame = None
                        last_state["last_error"] = "blank_frame"
                    elif stable_frame:
                        if prev_frame is not None:
                            diff_val = frame_mean_diff(prev_frame, curr_frame)
                            last_state["frame_diff"] = round(diff_val, 3)
                            if diff_val >= threshold:
                                streak = 0
                        else:
                            streak = 0
                        prev_frame = curr_frame
                    elif change:
                        if baseline_frame is None:
                            baseline_frame = curr_frame
                            predicates_ok = False
                            last_state["frame_diff"] = 0.0
                        else:
                            diff_val = frame_mean_diff(baseline_frame, curr_frame)
                            last_state["frame_diff"] = round(diff_val, 3)
                            if diff_val < threshold:
                                predicates_ok = False

                if time.monotonic() > mono_deadline:
                    raise WaitTimeoutError(
                        f"Wait timed out after {time.monotonic() - started:.1f}s.",
                        last_state=last_state,
                    )

                if predicates_ok:
                    streak += 1
                    if streak >= required_streak:
                        return {
                            "matched": True,
                            "elapsed_sec": round(time.monotonic() - started, 2),
                            "samples": streak,
                            "app_pkg": meta["app_pkg"],
                        }
                else:
                    streak = 0

            except ValidationError:
                raise
            except PhontrolError as exc:
                streak = 0
                prev_tree_sig = None
                prev_frame = None
                last_state["last_error"] = exc.code

            sleep_for = min(interval, max(0.0, mono_deadline - time.monotonic()))
            if sleep_for > 0:
                time.sleep(sleep_for)
