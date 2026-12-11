from __future__ import annotations

import json
import math
import time
from pathlib import Path
from typing import Any

from phontrol.adb import validate_package_name, validate_uri
from phontrol.driver import PhoneDriver, parse_coord, parse_target
from phontrol.errors import PhontrolError, ValidationError
from phontrol.media import take_screenshot

MAX_BATCH_STEPS = 50
MAX_STEP_SLEEP_SEC = 30.0
MAX_TOTAL_SLEEP_SEC = 60.0
ALLOWED_ACTIONS = {
    "tap",
    "tap_text",
    "swipe",
    "drag",
    "scroll",
    "type",
    "key",
    "open",
    "wait",
    "sleep",
    "screen",
    "shot",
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
        if step.get("pkg") is not None:
            validate_package_name(str(step["pkg"]))
    elif action == "wait":
        _check_bools(idx, step, ("settle", "stable_frame", "ocr", "allow_blank"))
        for sk in ("text", "gone", "pkg"):
            if step.get(sk) is not None and (not isinstance(step[sk], str) or not step[sk]):
                raise ValidationError("invalid_batch_step", f"Step {idx} (wait): {sk!r} must be a non-empty string.")
        if not any(step.get(k) for k in ("text", "gone", "pkg", "settle", "stable_frame")):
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
        _check_bools(idx, step, ("raw",))
        if "max_dim" in step and (not _is_int(step["max_dim"]) or step["max_dim"] < 0):
            raise ValidationError("invalid_batch_step", f"Step {idx}: max_dim must be int >= 0.")
        if "quality" in step and (not _is_int(step["quality"]) or not (1 <= step["quality"] <= 95)):
            raise ValidationError("invalid_batch_step", f"Step {idx}: quality must be int in 1..95.")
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
    if action == "wait":
        return driver.wait_for(
            text=step.get("text"),
            gone=step.get("gone"),
            pkg=step.get("pkg"),
            settle=bool(step.get("settle", False)),
            stable_frame=bool(step.get("stable_frame", False)),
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
        res = take_screenshot(
            driver.adb,
            driver.device.serial,
            out_path=Path(str(step["path"])),
            max_dim=int(step.get("max_dim", 1280)),
            quality=int(step.get("quality", 80)),
            raw=bool(step.get("raw", False)),
        )
        return res.to_dict()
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
