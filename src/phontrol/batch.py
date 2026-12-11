from __future__ import annotations

import json
import math
import time
from pathlib import Path
from typing import Any

from phontrol.adb import validate_device_path, validate_package_name, validate_uri
from phontrol.conditions import BATTERY_STATUS_MAP, NET_MODES, battery_reset, battery_set, net_set
from phontrol.driver import PhoneDriver, parse_coord, parse_target
from phontrol.errors import PhontrolError, ValidationError
from phontrol.intents import share_content
from phontrol.popups import MAX_DIALOGS_CAP, VALID_POLICIES, dismiss_popups
from phontrol.vision import MAX_GRID_STEP, MIN_GRID_STEP, parse_crop_rect, parse_scales

MAX_BATCH_STEPS = 100
MAX_STEP_SLEEP_SEC = 30.0
MAX_TOTAL_SLEEP_SEC = 60.0
ALLOWED_ACTIONS = {
    "tap",
    "tap_text",
    "hold",
    "swipe",
    "drag",
    "scroll",
    "type",
    "key",
    "open",
    "share",
    "wait",
    "sleep",
    "screen",
    "shot",
    "find_image",
    "popup_dismiss",
    "net",
    "battery",
    "app_launch",
    "app_stop",
}


def parse_batch_document(raw_text: str) -> list[dict[str, Any]]:
    """Parse and statically validate all batch steps before acquiring any device lock."""
    try:
        loaded = json.loads(raw_text)
    except (json.JSONDecodeError, ValueError) as exc:
        raise ValidationError("invalid_batch_json", f"Invalid batch JSON: {exc}") from exc

    if isinstance(loaded, dict) and "steps" in loaded:
        steps_raw = loaded["steps"]
    elif isinstance(loaded, list):
        steps_raw = loaded
    else:
        raise ValidationError("invalid_batch_schema", "Batch input must be a JSON list or {'steps': [...]}.")

    if not isinstance(steps_raw, list) or not steps_raw:
        raise ValidationError("invalid_batch_schema", "Batch must contain at least 1 step.")
    if len(steps_raw) > MAX_BATCH_STEPS:
        raise ValidationError("batch_too_large", f"Batch exceeds maximum of {MAX_BATCH_STEPS} steps.")

    validated: list[dict[str, Any]] = []
    total_sleep = 0.0
    for idx, step in enumerate(steps_raw):
        if not isinstance(step, dict):
            raise ValidationError("invalid_batch_step", f"Step {idx} must be a JSON object.")
        action = step.get("action")
        if not isinstance(action, str) or action not in ALLOWED_ACTIONS:
            raise ValidationError(
                "invalid_batch_action",
                f"Step {idx} has unsupported action {action!r}. Allowed: {', '.join(sorted(ALLOWED_ACTIONS))}.",
            )
        total_sleep += _validate_step(idx, action, step)
        if total_sleep > MAX_TOTAL_SLEEP_SEC:
            raise ValidationError(
                "batch_sleep_limit",
                f"Total batch sleep exceeds {MAX_TOTAL_SLEEP_SEC:.0f}s cap.",
            )
        validated.append(step)
    return validated


def _require_str(idx: int, step: dict[str, Any], key: str) -> str:
    val = step.get(key)
    if not isinstance(val, str) or not val:
        raise ValidationError("invalid_batch_step", f"Step {idx} ({step['action']}) requires non-empty string {key!r}.")
    return val


def _is_int(val: object) -> bool:
    return isinstance(val, int) and not isinstance(val, bool)


def _to_finite_float(val: object) -> float | None:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return None
    try:
        fval = float(val)
    except OverflowError:
        return None
    if not math.isfinite(fval):
        return None
    return fval


def _check_bools(idx: int, step: dict[str, Any], keys: tuple[str, ...]) -> None:
    for key in keys:
        if key in step and not isinstance(step[key], bool):
            raise ValidationError("invalid_batch_step", f"Step {idx}: {key!r} must be a boolean.")


def _validate_step(idx: int, action: str, step: dict[str, Any]) -> float:
    if action == "tap":
        parse_target(_require_str(idx, step, "target"))
        _check_bools(idx, step, ("double", "verify", "strict_bounds"))
        long_ms = step.get("long_ms")
        if long_ms is not None and (not _is_int(long_ms) or long_ms < 50):
            raise ValidationError("invalid_batch_step", f"Step {idx}: long_ms must be int >= 50.")
    elif action == "hold":
        parse_target(_require_str(idx, step, "target"))
        _check_bools(idx, step, ("verify", "strict_bounds"))
        ms = step.get("ms", 1000)
        if not _is_int(ms) or ms < 50:
            raise ValidationError("invalid_batch_step", f"Step {idx}: ms must be int >= 50.")
    elif action == "tap_text":
        _require_str(idx, step, "query")
        _check_bools(idx, step, ("exact", "ocr", "ocr_fallback", "double"))
        index = step.get("index")
        if index is not None and (not _is_int(index) or index < 0):
            raise ValidationError("invalid_batch_step", f"Step {idx}: index must be int >= 0.")
        long_ms = step.get("long_ms")
        if long_ms is not None and (not _is_int(long_ms) or long_ms < 50):
            raise ValidationError("invalid_batch_step", f"Step {idx}: long_ms must be int >= 50.")
    elif action in ("swipe", "drag"):
        parse_coord(_require_str(idx, step, "start"))
        parse_coord(_require_str(idx, step, "end"))
        ms = step.get("ms", 300 if action == "swipe" else 650)
        if not _is_int(ms) or ms < 10:
            raise ValidationError("invalid_batch_step", f"Step {idx}: ms must be int >= 10.")
    elif action == "scroll":
        direction = _require_str(idx, step, "direction")
        if direction not in ("up", "down", "left", "right"):
            raise ValidationError("invalid_batch_step", f"Step {idx}: invalid scroll direction {direction!r}.")
        dist = _to_finite_float(step.get("distance", 0.6))
        if dist is None or not (0.1 <= dist <= 0.9):
            raise ValidationError("invalid_batch_step", f"Step {idx}: distance must be finite number in 0.1..0.9.")
        ms = step.get("ms", 350)
        if not _is_int(ms) or ms < 10:
            raise ValidationError("invalid_batch_step", f"Step {idx}: ms must be int >= 10.")
    elif action == "type":
        if not isinstance(step.get("text"), str):
            raise ValidationError("invalid_batch_step", f"Step {idx} (type) requires string 'text'.")
        _check_bools(idx, step, ("clear", "enter", "verify", "allow_ascii_fallback"))
        if step.get("ref") is not None:
            parse_target(str(step["ref"]))
    elif action == "key":
        _require_str(idx, step, "key")
    elif action == "open":
        validate_uri(_require_str(idx, step, "uri"))
        mime_val = step.get("mime")
        if mime_val is not None and (
            not isinstance(mime_val, str) or any(ch in mime_val for ch in ("\x00", "\r", "\n"))
        ):
            raise ValidationError("invalid_batch_step", f"Step {idx} (open): 'mime' must be a valid string.")
        if step.get("pkg") is not None:
            if not isinstance(step["pkg"], str):
                raise ValidationError("invalid_batch_step", f"Step {idx} (open): 'pkg' must be a package string.")
            validate_package_name(step["pkg"])
    elif action == "share":
        _check_bools(idx, step, ("overwrite",))
        file_val = step.get("file")
        text_val = step.get("text")
        if file_val is not None and (not isinstance(file_val, str) or not file_val):
            raise ValidationError("invalid_batch_step", f"Step {idx} (share): 'file' must be a non-empty string.")
        if text_val is not None and not isinstance(text_val, str):
            raise ValidationError("invalid_batch_step", f"Step {idx} (share): 'text' must be a string.")
        if not file_val and not text_val:
            raise ValidationError("invalid_batch_step", f"Step {idx} (share) requires 'file' and/or 'text'.")
        mime_val = step.get("mime")
        if mime_val is not None and (
            not isinstance(mime_val, str) or any(ch in mime_val for ch in ("\x00", "\r", "\n"))
        ):
            raise ValidationError("invalid_batch_step", f"Step {idx} (share): 'mime' must be a valid string.")
        if step.get("remote") is not None:
            if not isinstance(step["remote"], str) or not step["remote"]:
                raise ValidationError("invalid_batch_step", f"Step {idx} (share): 'remote' must be a non-empty string.")
            validate_device_path(step["remote"])
        if step.get("to") is not None:
            if not isinstance(step["to"], str):
                raise ValidationError("invalid_batch_step", f"Step {idx} (share): 'to' must be a package string.")
            validate_package_name(step["to"])
    elif action == "wait":
        _check_bools(idx, step, ("settle", "stable_frame", "change", "ocr", "allow_blank"))
        if step.get("change") and step.get("stable_frame"):
            raise ValidationError(
                "invalid_batch_step", f"Step {idx} (wait): cannot combine 'change' and 'stable_frame'."
            )
        for sk in ("text", "gone", "pkg", "crop"):
            if step.get(sk) is not None and (not isinstance(step[sk], str) or not step[sk]):
                raise ValidationError("invalid_batch_step", f"Step {idx} (wait): {sk!r} must be a non-empty string.")
        if step.get("crop") is not None:
            parse_crop_rect(str(step["crop"]), 100_000, 100_000)
        if not any(step.get(k) for k in ("text", "gone", "pkg", "settle", "stable_frame", "change")):
            raise ValidationError("invalid_batch_step", f"Step {idx} (wait) requires at least one predicate.")
        if step.get("pkg") is not None:
            validate_package_name(str(step["pkg"]))
        v = step.get("samples", 3)
        if not _is_int(v) or v < 1:
            raise ValidationError("invalid_batch_step", f"Step {idx}: samples must be int >= 1.")
        for k in ("threshold", "interval", "timeout"):
            if k in step:
                fval = _to_finite_float(step[k])
                if fval is None or fval <= 0:
                    raise ValidationError("invalid_batch_step", f"Step {idx}: {k} must be positive finite number.")
    elif action == "sleep":
        secs = _to_finite_float(step.get("seconds"))
        if secs is None or not (0.0 <= secs <= MAX_STEP_SLEEP_SEC):
            raise ValidationError(
                "invalid_batch_step",
                f"Step {idx} (sleep) requires finite 'seconds' between 0 and {MAX_STEP_SLEEP_SEC:.0f}.",
            )
        return secs
    elif action == "screen":
        _check_bools(idx, step, ("diff", "ocr", "ocr_auto", "all"))
        if "max_elements" in step and (not _is_int(step["max_elements"]) or step["max_elements"] < 1):
            raise ValidationError("invalid_batch_step", f"Step {idx}: max_elements must be int >= 1.")
    elif action == "shot":
        _require_str(idx, step, "path")
        _check_bools(idx, step, ("raw", "annotate", "ocr", "grid"))
        if step.get("raw") and (step.get("annotate") or step.get("grid") or step.get("crop") is not None):
            raise ValidationError(
                "invalid_batch_step", f"Step {idx} (shot): 'raw' cannot be combined with overlays/crop."
            )
        if "max_dim" in step and (not _is_int(step["max_dim"]) or step["max_dim"] < 0):
            raise ValidationError("invalid_batch_step", f"Step {idx}: max_dim must be int >= 0.")
        if "quality" in step and (not _is_int(step["quality"]) or not (1 <= step["quality"] <= 95)):
            raise ValidationError("invalid_batch_step", f"Step {idx}: quality must be int in 1..95.")
        if "grid_step" in step and (
            not _is_int(step["grid_step"]) or not (MIN_GRID_STEP <= step["grid_step"] <= MAX_GRID_STEP)
        ):
            raise ValidationError(
                "invalid_batch_step",
                f"Step {idx}: grid_step must be int in {MIN_GRID_STEP}..{MAX_GRID_STEP}.",
            )
        if step.get("crop") is not None:
            if not isinstance(step["crop"], str):
                raise ValidationError("invalid_batch_step", f"Step {idx}: crop must be 'x,y,w,h' string.")
            parse_crop_rect(step["crop"], 100_000, 100_000)
    elif action == "find_image":
        _require_str(idx, step, "template")
        _check_bools(idx, step, ("tap", "allow_miss"))
        if "threshold" in step:
            fval = _to_finite_float(step["threshold"])
            if fval is None or not (0.1 <= fval <= 1.0):
                raise ValidationError("invalid_batch_step", f"Step {idx}: threshold must be in 0.1..1.0.")
        if step.get("crop") is not None:
            if not isinstance(step["crop"], str):
                raise ValidationError("invalid_batch_step", f"Step {idx}: crop must be 'x,y,w,h' string.")
            parse_crop_rect(step["crop"], 100_000, 100_000)
        if step.get("scales") is not None:
            if not isinstance(step["scales"], str):
                raise ValidationError("invalid_batch_step", f"Step {idx}: scales must be comma-separated string.")
            parse_scales(step["scales"])
        long_ms = step.get("long_ms")
        if long_ms is not None and (not _is_int(long_ms) or long_ms < 50):
            raise ValidationError("invalid_batch_step", f"Step {idx}: long_ms must be int >= 50.")
    elif action == "popup_dismiss":
        _check_bools(idx, step, ("dry_run",))
        policy = step.get("policy", "allow")
        if not isinstance(policy, str) or policy not in VALID_POLICIES:
            raise ValidationError("invalid_batch_step", f"Step {idx}: invalid popup policy {policy!r}.")
        mx = step.get("max", 3)
        if not _is_int(mx) or not (1 <= mx <= MAX_DIALOGS_CAP):
            raise ValidationError("invalid_batch_step", f"Step {idx}: max must be int in 1..{MAX_DIALOGS_CAP}.")
    elif action == "net":
        mode = _require_str(idx, step, "mode").lower()
        if mode not in NET_MODES:
            raise ValidationError("invalid_batch_step", f"Step {idx}: invalid net mode {mode!r}.")
        _check_bools(idx, step, ("force",))
    elif action == "battery":
        _check_bools(idx, step, ("reset", "unplug"))
        if not step.get("reset"):
            lvl = step.get("level")
            st = step.get("status")
            if lvl is None and st is None and not step.get("unplug"):
                raise ValidationError(
                    "invalid_batch_step",
                    f"Step {idx} (battery) requires reset, level, status, or unplug.",
                )
            if lvl is not None and (not _is_int(lvl) or not (0 <= lvl <= 100)):
                raise ValidationError("invalid_batch_step", f"Step {idx}: battery level must be int in 0..100.")
            if st is not None and (not isinstance(st, str) or st.lower() not in BATTERY_STATUS_MAP):
                raise ValidationError("invalid_batch_step", f"Step {idx}: invalid battery status {st!r}.")
    elif action in ("app_launch", "app_stop"):
        validate_package_name(_require_str(idx, step, "package"))
    return 0.0


def _dispatch_step(driver: PhoneDriver, step: dict[str, Any]) -> dict[str, Any]:
    action = str(step["action"])
    if action == "tap":
        return driver.tap(
            target=str(step["target"]),
            long_ms=step.get("long_ms"),
            double=bool(step.get("double", False)),
            verify=bool(step.get("verify", True)),
            strict_bounds=bool(step.get("strict_bounds", False)),
        )
    if action == "hold":
        return driver.hold(
            target=str(step["target"]),
            duration_ms=int(step.get("ms", 1000)),
            verify=bool(step.get("verify", True)),
            strict_bounds=bool(step.get("strict_bounds", False)),
        )
    if action == "tap_text":
        return driver.tap_text(
            query=str(step["query"]),
            exact=bool(step.get("exact", False)),
            ocr_mode="on" if step.get("ocr") else ("fallback" if step.get("ocr_fallback") else "off"),
            index=step.get("index"),
            long_ms=step.get("long_ms"),
            double=bool(step.get("double", False)),
        )
    if action in ("swipe", "drag"):
        default_ms = 300 if action == "swipe" else 650
        return driver.swipe(str(step["start"]), str(step["end"]), duration_ms=int(step.get("ms", default_ms)))
    if action == "scroll":
        return driver.scroll(
            direction=str(step["direction"]),
            distance=float(step.get("distance", 0.6)),
            duration_ms=int(step.get("ms", 350)),
        )
    if action == "type":
        return driver.type_text(
            text=str(step["text"]),
            ref=step.get("ref"),
            clear=bool(step.get("clear", False)),
            enter=bool(step.get("enter", False)),
            verify=bool(step.get("verify", True)),
            allow_ascii_fallback=bool(step.get("allow_ascii_fallback", False)),
        )
    if action == "key":
        return driver.press_key(str(step["key"]))
    if action == "open":
        out = driver.adb.open_uri(
            driver.device.serial,
            uri=str(step["uri"]),
            mime=step.get("mime"),
            pkg=step.get("pkg"),
        )
        return {"uri": step["uri"], "output": out}
    if action == "share":
        return share_content(
            adb=driver.adb,
            serial=driver.device.serial,
            file_path=Path(str(step["file"])) if step.get("file") else None,
            text=step.get("text"),
            to_pkg=step.get("to"),
            mime=step.get("mime"),
            remote_path=step.get("remote"),
            overwrite=bool(step.get("overwrite", True)),
        )
    if action == "wait":
        return driver.wait_for(
            text=step.get("text"),
            gone=step.get("gone"),
            pkg=step.get("pkg"),
            settle=bool(step.get("settle", False)),
            stable_frame=bool(step.get("stable_frame", False)),
            change=bool(step.get("change", False)),
            crop=step.get("crop"),
            use_ocr=bool(step.get("ocr", False)),
            allow_blank=bool(step.get("allow_blank", False)),
            samples=int(step.get("samples", 3)),
            threshold=float(step.get("threshold", 1.5)),
            interval=float(step.get("interval", 0.3)),
            timeout=float(step.get("timeout", 30.0)),
        )
    if action == "sleep":
        secs = float(step["seconds"])
        time.sleep(secs)
        return {"slept_sec": secs}
    if action == "screen":
        return driver.capture_screen(
            diff=bool(step.get("diff", False)),
            session=str(step.get("session", "default")),
            ocr_mode="on" if step.get("ocr") else ("auto" if step.get("ocr_auto") else "off"),
            max_elements=None if step.get("all") else int(step.get("max_elements", 120)),
        )
    if action == "shot":
        res = driver.capture_shot(
            out_path=Path(str(step["path"])),
            max_dim=int(step.get("max_dim", 1280)),
            quality=int(step.get("quality", 80)),
            raw=bool(step.get("raw", False)),
            annotate=bool(step.get("annotate", False)),
            use_ocr=bool(step.get("ocr", False)),
            grid=bool(step.get("grid", False)),
            grid_step=int(step.get("grid_step", 200)),
            crop=step.get("crop"),
        )
        return res.to_dict()
    if action == "find_image":
        scales = parse_scales(str(step["scales"])) if step.get("scales") else (1.0,)
        res = driver.find_image(
            template_path=Path(str(step["template"])),
            threshold=float(step.get("threshold", 0.85)),
            crop=step.get("crop"),
            scales=scales,
            tap=bool(step.get("tap", False)),
            long_ms=step.get("long_ms"),
        )
        if not res["found"] and not bool(step.get("allow_miss", False)):
            raise PhontrolError(
                "image_not_found",
                f"Template {step['template']} not found (best score={res['score']} < {res['threshold']}).",
            )
        return res
    if action == "popup_dismiss":
        return dismiss_popups(
            driver,
            policy=str(step.get("policy", "allow")),
            max_dialogs=int(step.get("max", 3)),
            dry_run=bool(step.get("dry_run", False)),
        )
    if action == "net":
        return net_set(
            driver.adb,
            driver.device.serial,
            mode=str(step["mode"]),
            force=bool(step.get("force", False)),
        )
    if action == "battery":
        if step.get("reset"):
            return battery_reset(driver.adb, driver.device.serial)
        return battery_set(
            driver.adb,
            driver.device.serial,
            level=step.get("level"),
            status=step.get("status"),
            unplug=bool(step.get("unplug", False)),
        )
    if action == "app_launch":
        return driver.app_launch(str(step["package"]))
    if action == "app_stop":
        return driver.app_stop(str(step["package"]))
    raise ValidationError("invalid_batch_action", f"Unsupported batch action: {action!r}")


def execute_batch(
    driver: PhoneDriver,
    steps: list[dict[str, Any]],
    continue_on_error: bool = False,
) -> tuple[dict[str, Any], int]:
    """Execute pre-validated steps under one already-held device lock. Returns (report, exit_code)."""
    results: list[dict[str, Any]] = []
    first_exit_code = 0
    failed_count = 0

    for idx, step in enumerate(steps):
        action = str(step["action"])
        try:
            data = _dispatch_step(driver, step)
            results.append({"index": idx, "action": action, "ok": True, "data": data})
        except PhontrolError as err:
            failed_count += 1
            if first_exit_code == 0:
                first_exit_code = err.exit_code
            results.append(
                {
                    "index": idx,
                    "action": action,
                    "ok": False,
                    "error": {"code": err.code, "message": err.message},
                }
            )
            if not continue_on_error:
                break

    report: dict[str, Any] = {
        "total": len(steps),
        "executed": len(results),
        "failed": failed_count,
        "continue_on_error": continue_on_error,
        "steps": results,
    }
    return report, first_exit_code
