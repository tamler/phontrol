from __future__ import annotations

import json
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import click

from phontrol.adb import STAYON_MAP, AdbClient, ResolvedDevice
from phontrol.batch import execute_batch, parse_batch_document
from phontrol.conditions import BATTERY_STATUS_MAP, battery_reset, battery_set, battery_status, net_set, net_status
from phontrol.diagnostics import fetch_package_logs, fetch_vitals
from phontrol.doctor import run_doctor
from phontrol.driver import PhoneDriver
from phontrol.errors import EXIT_ERROR, PhontrolError, WaitTimeoutError
from phontrol.intents import share_content
from phontrol.macro import macro_record_step, macro_run, macro_start, macro_status, macro_stop
from phontrol.media import (
    MAX_RECORD_SECONDS,
    push_media,
    record_discard,
    record_start,
    record_status,
    record_stop,
)
from phontrol.notifications import fetch_notifications, wait_for_otp
from phontrol.ocr import run_ocr_with_backend
from phontrol.popups import dismiss_popups
from phontrol.session import format_session_summary, session_start, session_status, session_stop
from phontrol.skill import install_skill, load_bundled_skill
from phontrol.state import DeviceStateStore, resolve_state_dir
from phontrol.vision import parse_scales


@dataclass
class CliContext:
    serial: str | None
    as_json: bool
    state_dir: Path
    lock_timeout: float


def _emit_ok(ctx: CliContext, command: str, data: Any, text: str, device: str | None = None) -> None:
    if ctx.as_json:
        payload = {"ok": True, "command": command, "device": device, "data": data}
        click.echo(json.dumps(payload, ensure_ascii=False))
    elif text:
        click.echo(text)


def _emit_error(ctx: CliContext, command: str, err: PhontrolError) -> None:
    if ctx.as_json:
        err_obj: dict[str, Any] = {"code": err.code, "message": err.message}
        if isinstance(err, WaitTimeoutError) and err.last_state:
            err_obj["last_state"] = err.last_state
        click.echo(json.dumps({"ok": False, "command": command, "error": err_obj}, ensure_ascii=False))
    else:
        click.echo(f"Error [{err.code}]: {err.message}", err=True)
    raise SystemExit(err.exit_code)


def _make_driver(
    ctx: CliContext, timeout: float = 10.0
) -> tuple[AdbClient, ResolvedDevice, DeviceStateStore, PhoneDriver]:
    adb = AdbClient()
    resolved = adb.resolve_device(ctx.serial, timeout=timeout)
    store = DeviceStateStore(ctx.state_dir, resolved.device_key)
    driver = PhoneDriver(adb=adb, device=resolved, store=store)
    return adb, resolved, store, driver


@click.group()
@click.option("-s", "--serial", default=None, help="Target Android device serial (overrides PHONTROL_SERIAL).")
@click.option("--json", "as_json", is_flag=True, help="Emit machine-readable JSON output.")
@click.option("--state-dir", type=click.Path(path_type=Path), default=None, help="Override state directory.")
@click.option(
    "--lock-timeout",
    type=float,
    default=30.0,
    show_default=True,
    help="Per-device lock wait timeout (s).",
)
@click.pass_context
def cli(
    ctx: click.Context,
    serial: str | None,
    as_json: bool,
    state_dir: Path | None,
    lock_timeout: float,
) -> None:
    """phontrol — unattended, context-efficient Android phone control CLI for AI agents."""
    ctx.obj = CliContext(
        serial=serial,
        as_json=as_json,
        state_dir=resolve_state_dir(state_dir),
        lock_timeout=lock_timeout,
    )


@cli.command("devices")
@click.pass_obj
def cmd_devices(ctx: CliContext) -> None:
    """List attached Android devices."""
    try:
        adb = AdbClient()
        devices = adb.list_devices()
        data = [d.to_dict() for d in devices]
        if not devices:
            text = "No devices attached."
        else:
            lines = [f"{d.serial}\t{d.state}\t{d.model or d.product or '-'}" for d in devices]
            text = "\n".join(lines)
        _emit_ok(ctx, "devices", {"devices": data}, text, device=None)
    except PhontrolError as err:
        _emit_error(ctx, "devices", err)


@cli.command("status")
@click.pass_obj
def cmd_status(ctx: CliContext) -> None:
    """Show connected device identity, foreground app, display, and lock state."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        meta = adb.screen_meta(dev.serial)
        rec = record_status(adb, dev.serial, store)
        data = {
            "serial": dev.serial,
            "device_key": dev.device_key,
            "hardware_id_available": dev.hardware_id_available,
            "adb_endpoint": f"{dev.endpoint.host}:{dev.endpoint.port}",
            "recording": rec["status"],
            **meta,
        }
        text = (
            f"device={dev.serial} key={dev.device_key} "
            f"app={meta['app_pkg'] or 'unknown'} "
            f"size={meta['width']}x{meta['height']} rot={meta['rotation']} "
            f"awake={meta['awake']} locked={meta['locked']} rec={rec['status']}"
        )
        _emit_ok(ctx, "status", data, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "status", err)


@cli.command("screen")
@click.option("--diff", "use_diff", is_flag=True, help="Emit compact +/-/~ diff against last session view.")
@click.option("--session", default="default", show_default=True, help="Named diff baseline session.")
@click.option("--ocr", "ocr_on", is_flag=True, help="Always run macOS Vision OCR and merge pixel text.")
@click.option(
    "--ocr-auto",
    is_flag=True,
    help="Run Vision OCR automatically when UI tree is sparse (<5 nodes).",
)
@click.option("--max-elements", type=int, default=120, show_default=True, help="Max UI elements to output.")
@click.option("--max-ocr", type=int, default=80, show_default=True, help="Max OCR lines to output.")
@click.option("--all", "show_all", is_flag=True, help="Disable element and OCR output caps.")
@click.option("--strict-capture", is_flag=True, help="Fail if display changes mid-capture.")
@click.option("--shot", type=click.Path(path_type=Path), default=None, help="Also save screenshot to PATH.")
@click.pass_obj
def cmd_screen(
    ctx: CliContext,
    use_diff: bool,
    session: str,
    ocr_on: bool,
    ocr_auto: bool,
    max_elements: int,
    max_ocr: int,
    show_all: bool,
    strict_capture: bool,
    shot: Path | None,
) -> None:
    """Capture compact [ref] screen tree (+ optional OCR and diff)."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        ocr_mode = "on" if ocr_on else ("auto" if ocr_auto else "off")
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.capture_screen(
                diff=use_diff,
                session=session,
                ocr_mode=ocr_mode,
                max_elements=None if show_all else max_elements,
                max_ocr=None if show_all else max_ocr,
                strict_capture=strict_capture,
                shot_path=shot,
            )
        _emit_ok(ctx, "screen", res, res["rendered"], device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "screen", err)


@cli.command("tap")
@click.argument("target")
@click.option("--long", "long_ms", type=int, default=None, help="Long-press duration in milliseconds.")
@click.option("--double", is_flag=True, help="Double-tap target.")
@click.option("--verify/--no-verify", default=True, show_default=True, help="Re-verify ref before tapping.")
@click.option("--strict-bounds", is_flag=True, help="Reject ref if live center shifted >40px.")
@click.pass_obj
def cmd_tap(
    ctx: CliContext,
    target: str,
    long_ms: int | None,
    double: bool,
    verify: bool,
    strict_bounds: bool,
) -> None:
    """Tap a ref (<epoch>.<n>) or coordinates (x,y)."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.tap(
                target=target,
                long_ms=long_ms,
                double=double,
                verify=verify,
                strict_bounds=strict_bounds,
            )
            step: dict[str, Any] = {"action": "tap", "target": target}
            if long_ms is not None:
                step["long_ms"] = long_ms
            if double:
                step["double"] = True
            if not verify:
                step["verify"] = False
            if strict_bounds:
                step["strict_bounds"] = True
            macro_record_step(store, step)
        _emit_ok(ctx, "tap", res, f"tapped {target} @{res['x']},{res['y']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "tap", err)


@cli.command("hold")
@click.argument("target")
@click.option("--ms", "duration_ms", type=int, default=1000, show_default=True, help="Hold duration in milliseconds.")
@click.option("--verify/--no-verify", default=True, show_default=True, help="Re-verify ref before holding.")
@click.option("--strict-bounds", is_flag=True, help="Reject ref if live center shifted >40px.")
@click.pass_obj
def cmd_hold(
    ctx: CliContext,
    target: str,
    duration_ms: int,
    verify: bool,
    strict_bounds: bool,
) -> None:
    """Press and hold a ref (<epoch>.<n>) or coordinates (x,y)."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.hold(
                target=target,
                duration_ms=duration_ms,
                verify=verify,
                strict_bounds=strict_bounds,
            )
            step: dict[str, Any] = {"action": "hold", "target": target, "ms": duration_ms}
            if not verify:
                step["verify"] = False
            if strict_bounds:
                step["strict_bounds"] = True
            macro_record_step(store, step)
        _emit_ok(ctx, "hold", res, f"held {target} @{res['x']},{res['y']} ({duration_ms}ms)", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "hold", err)


@cli.command("swipe")
@click.argument("start")
@click.argument("end")
@click.option("--ms", "duration_ms", type=int, default=300, show_default=True, help="Duration in ms.")
@click.pass_obj
def cmd_swipe(ctx: CliContext, start: str, end: str, duration_ms: int) -> None:
    """Swipe from x1,y1 to x2,y2."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.swipe(start, end, duration_ms=duration_ms)
            macro_record_step(store, {"action": "swipe", "start": start, "end": end, "ms": duration_ms})
        _emit_ok(ctx, "swipe", res, f"swiped {start} -> {end} ({duration_ms}ms)", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "swipe", err)


@cli.command("drag")
@click.argument("start")
@click.argument("end")
@click.option("--ms", "duration_ms", type=int, default=650, show_default=True, help="Drag duration in ms.")
@click.pass_obj
def cmd_drag(ctx: CliContext, start: str, end: str, duration_ms: int) -> None:
    """Drag smoothly from x1,y1 to x2,y2."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.swipe(start, end, duration_ms=duration_ms)
            macro_record_step(store, {"action": "drag", "start": start, "end": end, "ms": duration_ms})
        _emit_ok(ctx, "drag", res, f"dragged {start} -> {end} ({duration_ms}ms)", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "drag", err)


@cli.command("scroll")
@click.argument("direction", type=click.Choice(["up", "down", "left", "right"]))
@click.option("--distance", type=float, default=0.6, show_default=True, help="Fraction of screen (0.1..0.9).")
@click.option("--ms", "duration_ms", type=int, default=350, show_default=True, help="Duration in ms.")
@click.pass_obj
def cmd_scroll(ctx: CliContext, direction: str, distance: float, duration_ms: int) -> None:
    """Scroll the screen in a direction (down scrolls content downward)."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.scroll(direction=direction, distance=distance, duration_ms=duration_ms)
            macro_record_step(
                store, {"action": "scroll", "direction": direction, "distance": distance, "ms": duration_ms}
            )
        _emit_ok(ctx, "scroll", res, f"scrolled {direction}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "scroll", err)


@cli.command("type")
@click.argument("text")
@click.option("--ref", default=None, help="Verify and tap ref (<epoch>.<n>) before typing.")
@click.option("--clear", is_flag=True, help="Clear focused input field before typing.")
@click.option("--enter", is_flag=True, help="Send Enter key after typing.")
@click.option("--verify/--no-verify", default=True, show_default=True, help="Verify --ref before tapping.")
@click.option(
    "--allow-ascii-fallback",
    is_flag=True,
    help="Allow adb input text if AdbKeyboard is unavailable (ASCII only).",
)
@click.pass_obj
def cmd_type(
    ctx: CliContext,
    text: str,
    ref: str | None,
    clear: bool,
    enter: bool,
    verify: bool,
    allow_ascii_fallback: bool,
) -> None:
    """Type full Unicode/emoji text via AdbKeyboard without touching clipboard."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.type_text(
                text=text,
                ref=ref,
                clear=clear,
                enter=enter,
                verify=verify,
                allow_ascii_fallback=allow_ascii_fallback,
            )
            step: dict[str, Any] = {"action": "type", "text": text}
            if ref is not None:
                step["ref"] = ref
            if clear:
                step["clear"] = True
            if enter:
                step["enter"] = True
            if not verify:
                step["verify"] = False
            if allow_ascii_fallback:
                step["allow_ascii_fallback"] = True
            macro_record_step(store, step)
        _emit_ok(ctx, "type", res, f"typed {res['chars']} chars ({res['method']})", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "type", err)


@cli.command("key")
@click.argument("key_name")
@click.pass_obj
def cmd_key(ctx: CliContext, key_name: str) -> None:
    """Press a hardware/navigation key (home, back, enter, recents, power, volup, voldown, KEYCODE_*)."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.press_key(key_name)
            macro_record_step(store, {"action": "key", "key": key_name})
        _emit_ok(ctx, "key", res, f"pressed {res['keycode']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "key", err)


@cli.command("open")
@click.argument("uri")
@click.option("--mime", default=None, help="Explicit MIME type for VIEW intent.")
@click.option("--pkg", default=None, help="Target package name.")
@click.pass_obj
def cmd_open(ctx: CliContext, uri: str, mime: str | None, pkg: str | None) -> None:
    """Open a URL, deep link, or content:// URI via ACTION_VIEW."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            out = adb.open_uri(dev.serial, uri=uri, mime=mime, pkg=pkg)
            step: dict[str, Any] = {"action": "open", "uri": uri}
            if mime:
                step["mime"] = mime
            if pkg:
                step["pkg"] = pkg
            macro_record_step(store, step)
        _emit_ok(
            ctx,
            "open",
            {"uri": uri, "mime": mime, "pkg": pkg, "output": out},
            f"opened {uri}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "open", err)


@cli.command("share")
@click.argument("file_path", type=click.Path(path_type=Path), required=False, default=None)
@click.option("--to", "to_pkg", default=None, help="Target Android package name (e.g. com.zhiliaoapp.musically).")
@click.option("--text", default=None, help="Caption or text payload (EXTRA_TEXT).")
@click.option("--mime", default=None, help="Override MIME type (auto-detected from file extension).")
@click.option("--remote", default=None, help="Custom remote destination path (default: /sdcard/DCIM/Phontrol/<name>).")
@click.option("--no-overwrite", is_flag=True, help="Fail if remote file already exists.")
@click.option("--index-timeout", type=float, default=6.0, show_default=True, help="Seconds to wait for MediaStore URI.")
@click.pass_obj
def cmd_share(
    ctx: CliContext,
    file_path: Path | None,
    to_pkg: str | None,
    text: str | None,
    mime: str | None,
    remote: str | None,
    no_overwrite: bool,
    index_timeout: float,
) -> None:
    """Push media (if provided) and share file/text directly to an app via ACTION_SEND."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = share_content(
                adb=adb,
                serial=dev.serial,
                file_path=file_path,
                text=text,
                to_pkg=to_pkg,
                mime=mime,
                remote_path=remote,
                overwrite=not no_overwrite,
                index_timeout=index_timeout,
            )
            step: dict[str, Any] = {"action": "share"}
            if file_path is not None:
                step["file"] = str(file_path.expanduser().resolve())
            if text is not None:
                step["text"] = text
            if to_pkg is not None:
                step["to"] = to_pkg
            if mime is not None:
                step["mime"] = mime
            if remote is not None:
                step["remote"] = remote
            if no_overwrite:
                step["overwrite"] = False
            macro_record_step(store, step)
        target_note = f" to {to_pkg}" if to_pkg else ""
        uri_note = f" ({res['media_uri']})" if res["media_uri"] else ""
        _emit_ok(ctx, "share", res, f"shared {res['mime']}{target_note}{uri_note}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "share", err)


@cli.command("wait")
@click.option("--text", default=None, help="Wait until substring appears in UI (or OCR with --ocr).")
@click.option("--gone", default=None, help="Wait until substring disappears.")
@click.option("--pkg", default=None, help="Wait until foreground package matches.")
@click.option("--settle", is_flag=True, help="Wait for consecutive identical UI dumps.")
@click.option("--stable-frame", is_flag=True, help="Wait for consecutive stable screenshot frames.")
@click.option("--change", is_flag=True, help="Wait until screenshot pixels change beyond --threshold from baseline.")
@click.option("--crop", default=None, help="Crop region 'x,y,w,h' for --stable-frame / --change.")
@click.option("--ocr", "use_ocr", is_flag=True, help="Include OCR when matching --text/--gone.")
@click.option("--allow-blank", is_flag=True, help="Allow all-black frames in --stable-frame / --change.")
@click.option(
    "--samples",
    type=int,
    default=3,
    show_default=True,
    help="Consecutive matching samples for settle/stable-frame.",
)
@click.option(
    "--threshold",
    type=float,
    default=1.5,
    show_default=True,
    help="Mean pixel diff threshold (0..255).",
)
@click.option("--interval", type=float, default=0.3, show_default=True, help="Polling interval in seconds.")
@click.option(
    "--timeout",
    type=float,
    default=30.0,
    show_default=True,
    help="Total monotonic deadline in seconds.",
)
@click.pass_obj
def cmd_wait(
    ctx: CliContext,
    text: str | None,
    gone: str | None,
    pkg: str | None,
    settle: bool,
    stable_frame: bool,
    change: bool,
    crop: str | None,
    use_ocr: bool,
    allow_blank: bool,
    samples: int,
    threshold: float,
    interval: float,
    timeout: float,
) -> None:
    """Wait until device UI or video frame satisfies all given predicates."""
    deadline = time.monotonic() + timeout
    try:
        _, dev, store, driver = _make_driver(ctx, timeout=min(timeout, 10.0))
        lock_rem = max(0.0, deadline - time.monotonic())
        with store.lock(timeout=min(ctx.lock_timeout, lock_rem)):
            res = driver.wait_for(
                text=text,
                gone=gone,
                pkg=pkg,
                settle=settle,
                stable_frame=stable_frame,
                change=change,
                crop=crop,
                use_ocr=use_ocr,
                allow_blank=allow_blank,
                samples=samples,
                threshold=threshold,
                interval=interval,
                timeout=timeout,
                deadline=deadline,
            )
            step: dict[str, Any] = {
                "action": "wait",
                "timeout": timeout,
                "samples": samples,
                "threshold": threshold,
                "interval": interval,
            }
            if text:
                step["text"] = text
            if gone:
                step["gone"] = gone
            if pkg:
                step["pkg"] = pkg
            if settle:
                step["settle"] = True
            if stable_frame:
                step["stable_frame"] = True
            if change:
                step["change"] = True
            if crop:
                step["crop"] = crop
            if use_ocr:
                step["ocr"] = True
            if allow_blank:
                step["allow_blank"] = True
            macro_record_step(store, step)
        _emit_ok(
            ctx,
            "wait",
            res,
            f"matched in {res['elapsed_sec']}s (app={res['app_pkg']})",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "wait", err)


@cli.command("shot")
@click.argument("out_path", type=click.Path(path_type=Path))
@click.option(
    "--max-dim",
    type=int,
    default=1280,
    show_default=True,
    help="Resize max edge to N px (0 disables).",
)
@click.option("--quality", type=int, default=80, show_default=True, help="JPEG quality (1..95).")
@click.option("--raw", is_flag=True, help="Save original unresized PNG bytes.")
@click.option("--annotate", is_flag=True, help="Draw Set-of-Mark [ref] boxes on the screenshot.")
@click.option("--ocr", "use_ocr", is_flag=True, help="Include OCR boxes when --annotate is set.")
@click.option("--grid", is_flag=True, help="Draw labeled device-pixel coordinate grid.")
@click.option("--grid-step", type=int, default=200, show_default=True, help="Grid line spacing in device pixels.")
@click.option("--crop", default=None, help="Crop region 'x,y,w,h' in device pixels.")
@click.pass_obj
def cmd_shot(
    ctx: CliContext,
    out_path: Path,
    max_dim: int,
    quality: int,
    raw: bool,
    annotate: bool,
    use_ocr: bool,
    grid: bool,
    grid_step: int,
    crop: str | None,
) -> None:
    """Capture a screenshot with optional Set-of-Mark annotations, coordinate grid, and crop."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.capture_shot(
                out_path=out_path,
                max_dim=max_dim,
                quality=quality,
                raw=raw,
                annotate=annotate,
                use_ocr=use_ocr,
                grid=grid,
                grid_step=grid_step,
                crop=crop,
            )
        blank_note = " blank_frame=true" if res.is_blank_frame else ""
        ann_note = f" annotations={len(res.annotations)}" if res.annotations is not None else ""
        grid_note = " grid=true" if res.grid else ""
        text = (
            f"saved {res.path} device_size={res.device_width}x{res.device_height} "
            f"image_size={res.image_width}x{res.image_height} scale={res.scale:.4f}"
            f"{ann_note}{grid_note}{blank_note}"
        )
        _emit_ok(ctx, "shot", res.to_dict(), text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "shot", err)


@cli.command("find-image")
@click.argument("template_path", type=click.Path(path_type=Path))
@click.option("--threshold", type=float, default=0.85, show_default=True, help="NCC match threshold (0.1..1.0).")
@click.option("--crop", default=None, help="Restrict search to region 'x,y,w,h' in device pixels.")
@click.option("--scales", default="1.0", show_default=True, help="Comma-separated scale factors (e.g. 0.8,1.0,1.2).")
@click.option("--tap", is_flag=True, help="Tap the matched center if found.")
@click.option("--long", "long_ms", type=int, default=None, help="Long-press duration in ms when --tap is set.")
@click.pass_obj
def cmd_find_image(
    ctx: CliContext,
    template_path: Path,
    threshold: float,
    crop: str | None,
    scales: str,
    tap: bool,
    long_ms: int | None,
) -> None:
    """Locate an icon or sprite template PNG on the current screen (and optionally tap it)."""
    try:
        parsed_scales = parse_scales(scales)
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.find_image(
                template_path=template_path,
                threshold=threshold,
                crop=crop,
                scales=parsed_scales,
                tap=tap,
                long_ms=long_ms,
            )
            step: dict[str, Any] = {
                "action": "find_image",
                "template": str(template_path.expanduser().resolve()),
                "threshold": threshold,
            }
            if crop:
                step["crop"] = crop
            if scales != "1.0":
                step["scales"] = scales
            if tap:
                step["tap"] = True
            if long_ms is not None:
                step["long_ms"] = long_ms
            macro_record_step(store, step)
        if not res["found"]:
            err_msg = f"Template {template_path.name} not found (best score={res['score']} < {threshold})."
            if ctx.as_json:
                click.echo(
                    json.dumps(
                        {
                            "ok": False,
                            "command": "find-image",
                            "device": dev.serial,
                            "data": res,
                            "error": {
                                "code": "image_not_found",
                                "message": err_msg,
                            },
                        },
                        ensure_ascii=False,
                    )
                )
                raise SystemExit(EXIT_ERROR)
            raise PhontrolError("image_not_found", err_msg)
        cx, cy = res["center"]
        tapped_note = " (tapped)" if res["tapped"] else ""
        _emit_ok(
            ctx,
            "find-image",
            res,
            f"found {template_path.name} score={res['score']} @{cx},{cy}{tapped_note}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "find-image", err)


@cli.command("ocr")
@click.argument("image_path", type=click.Path(path_type=Path))
@click.pass_obj
def cmd_ocr(ctx: CliContext, image_path: Path) -> None:
    """Run local OCR (macOS Vision or Tesseract fallback) on any local PNG/JPG image."""
    try:
        boxes, backend = run_ocr_with_backend(image_path)
        data = {
            "image": str(image_path),
            "backend": backend,
            "count": len(boxes),
            "boxes": [b.to_dict() for b in boxes],
        }
        text = "\n".join(f"ocr {json.dumps(b.text, ensure_ascii=False)} @{b.cx},{b.cy}" for b in boxes)
        _emit_ok(ctx, "ocr", data, text or "(no text detected)", device=None)
    except PhontrolError as err:
        _emit_error(ctx, "ocr", err)


@cli.command("push")
@click.argument("local_path", type=click.Path(path_type=Path))
@click.argument("remote_path", required=False, default=None)
@click.option(
    "--gallery",
    is_flag=True,
    help="Push into /sdcard/DCIM/Phontrol/ and verify MediaStore indexing.",
)
@click.option("--overwrite", is_flag=True, help="Overwrite existing remote file in gallery mode.")
@click.pass_obj
def cmd_push(ctx: CliContext, local_path: Path, remote_path: str | None, gallery: bool, overwrite: bool) -> None:
    """Push a local file to the phone (use --gallery for TikTok/CapCut/Photos visibility)."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = push_media(
                adb,
                dev.serial,
                local_path=local_path,
                remote_path=remote_path,
                gallery=gallery,
                overwrite=overwrite,
            )
        uri_part = f" uri={res['media_uri']}" if res.get("media_uri") else ""
        _emit_ok(
            ctx,
            "push",
            res,
            f"pushed {res['remote_path']} ({res['bytes']} bytes){uri_part}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "push", err)


@cli.command("pull")
@click.argument("remote_path")
@click.argument("local_path", type=click.Path(path_type=Path))
@click.pass_obj
def cmd_pull(ctx: CliContext, remote_path: str, local_path: Path) -> None:
    """Pull a file from the phone to the local machine."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            adb.pull_file(dev.serial, remote_path, local_path)
        size = local_path.stat().st_size if local_path.exists() else 0
        _emit_ok(
            ctx,
            "pull",
            {"remote_path": remote_path, "local_path": str(local_path), "bytes": size},
            f"pulled {remote_path} -> {local_path} ({size} bytes)",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "pull", err)


# --- App subgroup ---


@cli.group("app")
def cmd_app() -> None:
    """Install, launch, stop, clear, and inspect Android apps."""


@cmd_app.command("install")
@click.argument("apk_path", type=click.Path(path_type=Path))
@click.option("--replace/--no-replace", default=True, show_default=True)
@click.option("--grant/--no-grant", default=True, show_default=True)
@click.pass_obj
def cmd_app_install(ctx: CliContext, apk_path: Path, replace: bool, grant: bool) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.app_install(apk_path, replace=replace, grant=grant)
        _emit_ok(ctx, "app.install", res, res["output"] or f"installed {apk_path}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "app.install", err)


@cmd_app.command("uninstall")
@click.argument("package")
@click.pass_obj
def cmd_app_uninstall(ctx: CliContext, package: str) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.app_uninstall(package)
        _emit_ok(ctx, "app.uninstall", res, res["output"] or f"uninstalled {package}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "app.uninstall", err)


@cmd_app.command("launch")
@click.argument("package")
@click.pass_obj
def cmd_app_launch(ctx: CliContext, package: str) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.app_launch(package)
            macro_record_step(store, {"action": "app_launch", "package": package})
        _emit_ok(ctx, "app.launch", res, f"launched {package}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "app.launch", err)


@cmd_app.command("stop")
@click.argument("package")
@click.pass_obj
def cmd_app_stop(ctx: CliContext, package: str) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.app_stop(package)
            macro_record_step(store, {"action": "app_stop", "package": package})
        _emit_ok(ctx, "app.stop", res, f"stopped {package}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "app.stop", err)


@cmd_app.command("clear")
@click.argument("package")
@click.pass_obj
def cmd_app_clear(ctx: CliContext, package: str) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.app_clear(package)
        _emit_ok(ctx, "app.clear", res, f"cleared {package}: {res['output']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "app.clear", err)


@cmd_app.command("list")
@click.option("-3", "--third-party", is_flag=True, help="List only third-party installed apps.")
@click.pass_obj
def cmd_app_list(ctx: CliContext, third_party: bool) -> None:
    try:
        _, dev, _, driver = _make_driver(ctx)
        pkgs = driver.app_list(third_party=third_party)
        _emit_ok(
            ctx,
            "app.list",
            {"packages": pkgs, "count": len(pkgs)},
            "\n".join(pkgs),
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "app.list", err)


@cmd_app.command("current")
@click.pass_obj
def cmd_app_current(ctx: CliContext) -> None:
    try:
        adb, dev, _, _ = _make_driver(ctx)
        meta = adb.screen_meta(dev.serial)
        data = {"app_pkg": meta["app_pkg"], "focus_window": meta["focus_window"]}
        _emit_ok(
            ctx,
            "app.current",
            data,
            f"{meta['app_pkg']} ({meta['focus_window']})",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "app.current", err)


# --- Diagnostics ---


@cli.command("logs")
@click.argument("package")
@click.option(
    "--since",
    type=int,
    default=60,
    show_default=True,
    help="Lookback window in seconds (0 = all buffered).",
)
@click.option("--lines", type=int, default=120, show_default=True, help="Max attributed log lines.")
@click.option(
    "--level",
    type=click.Choice(["V", "D", "I", "W", "E", "F"], case_sensitive=False),
    default="I",
    show_default=True,
)
@click.option("--crash-only", is_flag=True, help="Show only fatal crash and ANR blocks.")
@click.option("--strict-attribution", is_flag=True, help="Exclude bare package-name mentions.")
@click.pass_obj
def cmd_logs(
    ctx: CliContext,
    package: str,
    since: int,
    lines: int,
    level: str,
    crash_only: bool,
    strict_attribution: bool,
) -> None:
    """Fetch logcat lines, crashes, and ANRs attributed to a package."""
    try:
        adb, dev, _, _ = _make_driver(ctx)
        res = fetch_package_logs(
            adb=adb,
            serial=dev.serial,
            pkg=package,
            since_seconds=since if since > 0 else None,
            max_lines=lines,
            min_level=level.upper(),
            crash_only=crash_only,
            strict_attribution=strict_attribution,
        )
        rendered_lines = [f"[{e['attribution']}] {e['line']}" for e in res["entries"]]
        if res["truncated"]:
            rendered_lines.append(f"# truncated to last {lines} lines")
        text = "\n".join(rendered_lines) if rendered_lines else f"(no matching logs for {package})"
        _emit_ok(ctx, "logs", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "logs", err)


@cli.command("vitals")
@click.option("--pkg", default=None, help="Include per-package memory (PSS) and HWUI gfxinfo stats.")
@click.pass_obj
def cmd_vitals(ctx: CliContext, pkg: str | None) -> None:
    """Inspect battery, thermals, display state, and optional app memory/FPS."""
    try:
        adb, dev, _, _ = _make_driver(ctx)
        res = fetch_vitals(adb, dev.serial, pkg=pkg)
        bat = res["battery"]
        parts = [f"battery={bat['level_pct']}% temp={bat['temp_c']}C"]
        if pkg:
            mem = res["memory"]
            gfx = res["gfxinfo"]
            mem_s = f"{mem['total_pss_kb']}KB" if mem.get("available") else mem.get("reason", "unavailable")
            gfx_s = (
                f"frames={gfx['total_frames']} janky={gfx['janky_pct']}% p95={gfx['p95_ms']}ms"
                if gfx.get("available")
                else "unavailable"
            )
            parts.append(f"mem({pkg})={mem_s}")
            parts.append(f"gfx({pkg})={gfx_s}")
        _emit_ok(ctx, "vitals", res, " · ".join(parts), device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "vitals", err)


# --- Recording subgroup ---


@cli.group("record")
def cmd_record() -> None:
    """Start, check, stop, or discard device screen recordings."""


@cmd_record.command("start")
@click.argument("out_path", type=click.Path(path_type=Path))
@click.option(
    "--time-limit",
    type=int,
    default=MAX_RECORD_SECONDS,
    show_default=True,
    help="Max duration (1..180s).",
)
@click.option("--bit-rate", type=int, default=4_000_000, show_default=True, help="Bit rate in bps.")
@click.option("--size", default=None, help="Optional WxH resolution.")
@click.option("--overwrite", is_flag=True, help="Allow overwriting existing local output file.")
@click.pass_obj
def cmd_record_start(
    ctx: CliContext,
    out_path: Path,
    time_limit: int,
    bit_rate: int,
    size: str | None,
    overwrite: bool,
) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = record_start(
                adb=adb,
                serial=dev.serial,
                store=store,
                local_out=out_path,
                time_limit=time_limit,
                bit_rate=bit_rate,
                size=size,
                overwrite=overwrite,
            )
        _emit_ok(
            ctx,
            "record.start",
            res,
            f"recording pid={res['pid']} -> {res['local_out']} (max {time_limit}s)",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "record.start", err)


@cmd_record.command("status")
@click.pass_obj
def cmd_record_status(ctx: CliContext) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        res = record_status(adb, dev.serial, store)
        _emit_ok(ctx, "record.status", res, f"record status: {res['status']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "record.status", err)


@cmd_record.command("stop")
@click.option(
    "--out",
    "out_override",
    type=click.Path(path_type=Path),
    default=None,
    help="Override local output path.",
)
@click.option("--overwrite", is_flag=True, help="Allow overwriting existing local file.")
@click.pass_obj
def cmd_record_stop(ctx: CliContext, out_override: Path | None, overwrite: bool) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = record_stop(adb, dev.serial, store, out_override=out_override, overwrite=overwrite)
        _emit_ok(
            ctx,
            "record.stop",
            res,
            f"saved recording {res['path']} ({res.get('bytes', 0)} bytes)",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "record.stop", err)


@cmd_record.command("discard")
@click.pass_obj
def cmd_record_discard(ctx: CliContext) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = record_discard(adb, dev.serial, store)
        _emit_ok(ctx, "record.discard", res, f"discarded={res['discarded']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "record.discard", err)


# --- Power, Wi-Fi, IME, State, Raw Shell ---


@cli.command("wake")
@click.pass_obj
def cmd_wake(ctx: CliContext) -> None:
    """Wake display, dismiss swipe keyguard, and verify unlocked state."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            meta = adb.wake(dev.serial)
        _emit_ok(ctx, "wake", meta, f"awake={meta['awake']} locked={meta['locked']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "wake", err)


@cli.command("stayon")
@click.argument("mode", type=click.Choice(sorted(STAYON_MAP.keys())))
@click.pass_obj
def cmd_stayon(ctx: CliContext, mode: str) -> None:
    """Configure Android stay_on_while_plugged_in setting."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = adb.set_stayon(dev.serial, mode)
        _emit_ok(ctx, "stayon", res, f"stayon: {res['previous']} -> {res['current']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "stayon", err)


@cli.group("wifi")
def cmd_wifi() -> None:
    """Enable or disable ADB over TCP/IP."""


@cmd_wifi.command("enable")
@click.option("--port", type=int, default=5555, show_default=True)
@click.pass_obj
def cmd_wifi_enable(ctx: CliContext, port: int) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = adb.wifi_enable(dev, port=port)
            store.save_wifi({"usb_serial": res["usb_serial"], "wifi_serial": res["wifi_serial"]})
        _emit_ok(
            ctx,
            "wifi.enable",
            res,
            f"connected {res['wifi_serial']} ({res['warning']})",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "wifi.enable", err)


@cmd_wifi.command("disable")
@click.pass_obj
def cmd_wifi_disable(ctx: CliContext) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            saved = store.load_wifi() or {}
            res = adb.wifi_disable(dev.serial, recorded_wifi_serial=str(saved.get("wifi_serial", "")))
            store.clear_wifi()
        _emit_ok(
            ctx,
            "wifi.disable",
            res,
            f"restored USB mode (disconnected={res['disconnected']})",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "wifi.disable", err)


@cli.group("ime")
def cmd_ime() -> None:
    """Manage input method recovery."""


@cmd_ime.command("restore")
@click.pass_obj
def cmd_ime_restore(ctx: CliContext) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.restore_ime()
        _emit_ok(ctx, "ime.restore", res, f"ime restore: {res}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "ime.restore", err)


@cli.group("state")
def cmd_state() -> None:
    """Manage local per-device ref/diff state."""


@cmd_state.command("reset")
@click.pass_obj
def cmd_state_reset(ctx: CliContext) -> None:
    try:
        _, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            new_epoch = store.reset_refs()
        _emit_ok(
            ctx,
            "state.reset",
            {"device_key": dev.device_key, "epoch": new_epoch},
            f"reset refs/sessions for {dev.device_key}; epoch={new_epoch}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "state.reset", err)


@cli.command("doctor")
@click.option("--strict", is_flag=True, help="Exit 1 if any check reports status 'fail'.")
@click.pass_obj
def cmd_doctor(ctx: CliContext, strict: bool) -> None:
    """Inspect local ADB, connected devices, IME, and OCR setup without mutating state."""
    res = run_doctor(serial_flag=ctx.serial)
    lines: list[str] = []
    for item in res["checks"]:
        tag = str(item["status"]).upper()
        line = f"[{tag}] {item['name']}: {item['detail']}"
        if item.get("hint"):
            line += f"\n       hint: {item['hint']}"
        lines.append(line)
    _emit_ok(ctx, "doctor", res, "\n".join(lines), device=None)
    if strict and not res["healthy"]:
        raise SystemExit(EXIT_ERROR)


@cli.group("skill")
def cmd_skill() -> None:
    """Print or install the bundled phontrol agent SKILL.md."""


@cmd_skill.command("print")
@click.pass_obj
def cmd_skill_print(ctx: CliContext) -> None:
    """Print the bundled SKILL.md."""
    try:
        content = load_bundled_skill()
        _emit_ok(ctx, "skill.print", {"content": content, "bytes": len(content.encode("utf-8"))}, content, device=None)
    except PhontrolError as err:
        _emit_error(ctx, "skill.print", err)


@cmd_skill.command("install")
@click.option(
    "--target",
    type=click.Choice(["agents", "claude", "both"]),
    default="agents",
    show_default=True,
    help="Target skill directory (~/.agents/skills, ~/.claude/skills, or both).",
)
@click.option("--force", is_flag=True, help="Overwrite non-phontrol files or symlinks.")
@click.pass_obj
def cmd_skill_install(ctx: CliContext, target: str, force: bool) -> None:
    """Install the bundled SKILL.md for Claude Code, Codex, Antigravity, etc."""
    try:
        res = install_skill(target=target, force=force)
        text = "installed SKILL.md -> " + ", ".join(res["installed"])
        _emit_ok(ctx, "skill.install", res, text, device=None)
    except PhontrolError as err:
        _emit_error(ctx, "skill.install", err)


@cli.command("tap-text")
@click.argument("query")
@click.option("--exact", is_flag=True, help="Require exact case-insensitive label match.")
@click.option("--ocr", "ocr_on", is_flag=True, help="Search both UI tree and OCR text.")
@click.option("--ocr-fallback", is_flag=True, help="Run OCR only if UI tree has no match.")
@click.option("--index", type=int, default=None, help="0-based index when multiple elements match.")
@click.option("--long", "long_ms", type=int, default=None, help="Long-press duration in ms.")
@click.option("--double", is_flag=True, help="Double-tap matched element.")
@click.pass_obj
def cmd_tap_text(
    ctx: CliContext,
    query: str,
    exact: bool,
    ocr_on: bool,
    ocr_fallback: bool,
    index: int | None,
    long_ms: int | None,
    double: bool,
) -> None:
    """Find text in UI tree (or OCR) and tap it in a single turn."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        ocr_mode = "on" if ocr_on else ("fallback" if ocr_fallback else "off")
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.tap_text(
                query=query,
                exact=exact,
                ocr_mode=ocr_mode,
                index=index,
                long_ms=long_ms,
                double=double,
            )
            step: dict[str, Any] = {"action": "tap_text", "query": query}
            if exact:
                step["exact"] = True
            if ocr_on:
                step["ocr"] = True
            if ocr_fallback:
                step["ocr_fallback"] = True
            if index is not None:
                step["index"] = index
            if long_ms is not None:
                step["long_ms"] = long_ms
            if double:
                step["double"] = True
            macro_record_step(store, step)
        _emit_ok(
            ctx,
            "tap-text",
            res,
            f"tapped ({res['source']}) {res['matched_label']!r} @{res['x']},{res['y']}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "tap-text", err)


@cli.command("read-list")
@click.option("--direction", type=click.Choice(["down", "up"]), default="down", show_default=True)
@click.option("--max-screens", type=int, default=5, show_default=True, help="Max pages to read (1..20).")
@click.option("--max-items", type=int, default=200, show_default=True, help="Max items to collect (1..1000).")
@click.option("--distance", type=float, default=0.6, show_default=True, help="Scroll fraction (0.1..0.9).")
@click.option("--settle-ms", type=int, default=450, show_default=True, help="Pause after each swipe (ms).")
@click.pass_obj
def cmd_read_list(
    ctx: CliContext,
    direction: str,
    max_screens: int,
    max_items: int,
    distance: float,
    settle_ms: int,
) -> None:
    """Scroll a list and return overlap-deduplicated items in one call."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.read_list(
                direction=direction,
                max_screens=max_screens,
                max_items=max_items,
                distance=distance,
                settle_ms=settle_ms,
            )
        header = (
            f"read-list app={res['app_pkg'] or 'unknown'} pages={res['pages_read']} "
            f"items={res['count']} stopped={res['stopped_reason']}"
        )
        lines = [header, *(json.dumps(item, ensure_ascii=False) for item in res["items"])]
        _emit_ok(ctx, "read-list", res, "\n".join(lines), device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "read-list", err)


@cli.command("batch")
@click.argument("source")
@click.option("--continue-on-error", is_flag=True, help="Continue running remaining steps after a failure.")
@click.pass_obj
def cmd_batch(ctx: CliContext, source: str, continue_on_error: bool) -> None:
    """Run a JSON batch of steps (file path or '-' for stdin) under one device lock."""
    try:
        if source == "-":
            raw_text = sys.stdin.read()
        else:
            path = Path(source)
            if not path.exists() or not path.is_file():
                raise PhontrolError("file_not_found", f"Batch file not found: {path}")
            raw_text = path.read_text(encoding="utf-8")
        steps = parse_batch_document(raw_text)
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            report, exit_code = execute_batch(driver, steps, continue_on_error=continue_on_error)
        if exit_code != 0:
            if ctx.as_json:
                first_err = next(
                    (s["error"] for s in report["steps"] if not s["ok"]),
                    {"code": "batch_failed", "message": "One or more batch steps failed."},
                )
                click.echo(
                    json.dumps(
                        {
                            "ok": False,
                            "command": "batch",
                            "device": dev.serial,
                            "data": report,
                            "error": first_err,
                        },
                        ensure_ascii=False,
                    )
                )
            else:
                click.echo(
                    f"Batch failed ({report['failed']}/{report['executed']} failed of {report['total']} steps).",
                    err=True,
                )
            raise SystemExit(exit_code)
        _emit_ok(
            ctx,
            "batch",
            report,
            f"batch ok: {report['executed']}/{report['total']} steps succeeded",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "batch", err)


@cli.command("notifications")
@click.option("--max", "max_items", type=int, default=30, show_default=True, help="Max active notifications (1..100).")
@click.option("--pkg", default=None, help="Filter notifications by package name.")
@click.option("--redact", is_flag=True, help="Omit --noredact when querying dumpsys notification.")
@click.pass_obj
def cmd_notifications(ctx: CliContext, max_items: int, pkg: str | None, redact: bool) -> None:
    """Read active posted notifications from the device."""
    try:
        adb, dev, _, _ = _make_driver(ctx)
        res = fetch_notifications(adb, dev.serial, max_items=max_items, pkg_filter=pkg, redact=redact)
        lines = [
            f"[{n['package']}] {json.dumps(n['title'], ensure_ascii=False)}: "
            f"{json.dumps(n['text'], ensure_ascii=False)}"
            for n in res["notifications"]
        ]
        if res["truncated"]:
            lines.append(f"# truncated to {max_items} notifications")
        _emit_ok(ctx, "notifications", res, "\n".join(lines) or "(no active notifications)", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "notifications", err)


@cli.group("clipboard")
def cmd_clipboard() -> None:
    """Explicit opt-in clipboard get/set (independent of `phontrol type`)."""


@cmd_clipboard.command("get")
@click.pass_obj
def cmd_clipboard_get(ctx: CliContext) -> None:
    """Read Android clipboard text."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.clipboard_get()
        _emit_ok(ctx, "clipboard.get", res, res["text"], device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "clipboard.get", err)


@cmd_clipboard.command("set")
@click.argument("text")
@click.pass_obj
def cmd_clipboard_set(ctx: CliContext, text: str) -> None:
    """Write text to Android clipboard."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.clipboard_set(text)
        _emit_ok(ctx, "clipboard.set", res, f"clipboard set ({res['chars']} chars)", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "clipboard.set", err)


@cli.command("rotate")
@click.argument(
    "mode",
    type=click.Choice(
        ["auto", "portrait", "landscape", "reverse-portrait", "reverse-landscape", "0", "90", "180", "270"]
    ),
)
@click.pass_obj
def cmd_rotate(ctx: CliContext, mode: str) -> None:
    """Set device screen rotation (relative to natural orientation) or auto-rotate."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.rotate(mode)
        _emit_ok(ctx, "rotate", res, f"rotation set to {res['mode']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "rotate", err)


@cli.command("theme")
@click.argument("mode", type=click.Choice(["light", "dark", "auto"]))
@click.pass_obj
def cmd_theme(ctx: CliContext, mode: str) -> None:
    """Switch Android UI night mode (light, dark, auto)."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = driver.set_theme(mode)
        _emit_ok(ctx, "theme", res, f"theme={res['theme']} ({res['readback']})", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "theme", err)


@cli.group("popup")
def cmd_popup() -> None:
    """Detect and safely dismiss Android permission dialogs and nag modals."""


@cmd_popup.command("dismiss")
@click.option(
    "--policy",
    type=click.Choice(["allow", "deny", "dismiss"]),
    default="allow",
    show_default=True,
    help="Permission policy (allow/deny) or dismiss-only for nag popups.",
)
@click.option("--max", "max_dialogs", type=int, default=3, show_default=True, help="Max chained popups to dismiss.")
@click.option("--dry-run", is_flag=True, help="Report matching popup button without tapping.")
@click.pass_obj
def cmd_popup_dismiss(ctx: CliContext, policy: str, max_dialogs: int, dry_run: bool) -> None:
    """Dismiss active Android permission sheets and common nag popups safely."""
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = dismiss_popups(driver, policy=policy, max_dialogs=max_dialogs, dry_run=dry_run)
            if not dry_run:
                macro_record_step(store, {"action": "popup_dismiss", "policy": policy, "max": max_dialogs})
        if res["dismissed_count"] == 0:
            text = "no matching popup"
        else:
            parts = [f"{a['label']!r} ({a['reason']}) @{a['x']},{a['y']}" for a in res["actions"]]
            prefix = "would dismiss" if dry_run else "dismissed"
            text = f"{prefix} {res['dismissed_count']}: " + "; ".join(parts)
        _emit_ok(ctx, "popup.dismiss", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "popup.dismiss", err)


@cli.command("otp")
@click.option("--from", "sender_filter", default=None, help="Filter notifications by sender/title/package substring.")
@click.option("--pkg", "pkg_filter", default=None, help="Filter strictly by Android package name.")
@click.option("--timeout", type=float, default=30.0, show_default=True, help="Seconds to wait (0 = scan once).")
@click.option("--interval", type=float, default=1.0, show_default=True, help="Polling interval in seconds.")
@click.option("--since-now", is_flag=True, help="Ignore existing notifications and wait for a new OTP.")
@click.option("--min-digits", type=int, default=4, show_default=True, help="Minimum OTP digits.")
@click.option("--max-digits", type=int, default=8, show_default=True, help="Maximum OTP digits.")
@click.pass_obj
def cmd_otp(
    ctx: CliContext,
    sender_filter: str | None,
    pkg_filter: str | None,
    timeout: float,
    interval: float,
    since_now: bool,
    min_digits: int,
    max_digits: int,
) -> None:
    """Extract a verification/2FA OTP code from active or incoming notifications."""
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = wait_for_otp(
                adb=adb,
                serial=dev.serial,
                sender_filter=sender_filter,
                pkg_filter=pkg_filter,
                timeout=timeout,
                interval=interval,
                since_now=since_now,
                min_digits=min_digits,
                max_digits=max_digits,
            )
        _emit_ok(ctx, "otp", res, str(res["code"]), device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "otp", err)


@cli.group("net")
def cmd_net() -> None:
    """Inspect or simulate network conditions (Wi-Fi, mobile data, offline/online)."""


@cmd_net.command("status")
@click.pass_obj
def cmd_net_status(ctx: CliContext) -> None:
    try:
        adb, dev, _, _ = _make_driver(ctx)
        res = net_status(adb, dev.serial)
        text = (
            f"wifi={'on' if res['wifi_enabled'] else 'off'} "
            f"data={'on' if res['mobile_data_enabled'] else 'off'} "
            f"airplane={'on' if res['airplane_mode'] else 'off'} "
            f"ip={res['wifi_ip'] or 'none'}"
        )
        _emit_ok(ctx, "net.status", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "net.status", err)


@cmd_net.command("wifi")
@click.argument("state", type=click.Choice(["on", "off"]))
@click.option("--force", is_flag=True, help="Allow disabling Wi-Fi even over TCP/IP ADB.")
@click.pass_obj
def cmd_net_wifi(ctx: CliContext, state: str, force: bool) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        mode = f"wifi-{state}"
        with store.lock(timeout=ctx.lock_timeout):
            res = net_set(adb, dev.serial, mode=mode, force=force)
            macro_record_step(store, {"action": "net", "mode": mode, "force": force})
        _emit_ok(ctx, "net.wifi", res, f"net {mode}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "net.wifi", err)


@cmd_net.command("data")
@click.argument("state", type=click.Choice(["on", "off"]))
@click.pass_obj
def cmd_net_data(ctx: CliContext, state: str) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        mode = f"data-{state}"
        with store.lock(timeout=ctx.lock_timeout):
            res = net_set(adb, dev.serial, mode=mode)
            macro_record_step(store, {"action": "net", "mode": mode})
        _emit_ok(ctx, "net.data", res, f"net {mode}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "net.data", err)


@cmd_net.command("offline")
@click.option("--force", is_flag=True, help="Allow going offline even over TCP/IP ADB.")
@click.pass_obj
def cmd_net_offline(ctx: CliContext, force: bool) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = net_set(adb, dev.serial, mode="offline", force=force)
            macro_record_step(store, {"action": "net", "mode": "offline", "force": force})
        _emit_ok(ctx, "net.offline", res, "net offline", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "net.offline", err)


@cmd_net.command("online")
@click.pass_obj
def cmd_net_online(ctx: CliContext) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = net_set(adb, dev.serial, mode="online")
            macro_record_step(store, {"action": "net", "mode": "online"})
        _emit_ok(ctx, "net.online", res, "net online", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "net.online", err)


@cmd_net.command("reset")
@click.pass_obj
def cmd_net_reset(ctx: CliContext) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = net_set(adb, dev.serial, mode="reset")
            macro_record_step(store, {"action": "net", "mode": "reset"})
        _emit_ok(ctx, "net.reset", res, "net reset (online)", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "net.reset", err)


@cli.group("battery")
def cmd_battery() -> None:
    """Inspect or mock Android battery state for QA testing (zero root)."""


@cmd_battery.command("status")
@click.pass_obj
def cmd_battery_status(ctx: CliContext) -> None:
    try:
        adb, dev, _, _ = _make_driver(ctx)
        res = battery_status(adb, dev.serial)
        text = f"battery={res['level_pct']}% status={res['status']} temp={res['temp_c']}C usb={res['usb_powered']}"
        _emit_ok(ctx, "battery.status", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "battery.status", err)


@cmd_battery.command("set")
@click.option("--level", type=int, default=None, help="Mock battery percentage (0..100).")
@click.option(
    "--status",
    type=click.Choice(sorted(BATTERY_STATUS_MAP)),
    default=None,
    help="Mock charging status.",
)
@click.option("--unplug", is_flag=True, help="Simulate unplugged battery.")
@click.pass_obj
def cmd_battery_set(ctx: CliContext, level: int | None, status: str | None, unplug: bool) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = battery_set(adb, dev.serial, level=level, status=status, unplug=unplug)
            step: dict[str, Any] = {"action": "battery"}
            if level is not None:
                step["level"] = level
            if status is not None:
                step["status"] = status
            if unplug:
                step["unplug"] = True
            macro_record_step(store, step)
        bat = res["battery"]
        _emit_ok(
            ctx,
            "battery.set",
            res,
            f"battery mocked level={bat['level_pct']}% status={bat['status']}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "battery.set", err)


@cmd_battery.command("reset")
@click.pass_obj
def cmd_battery_reset(ctx: CliContext) -> None:
    try:
        adb, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = battery_reset(adb, dev.serial)
            macro_record_step(store, {"action": "battery", "reset": True})
        bat = res["battery"]
        _emit_ok(
            ctx,
            "battery.reset",
            res,
            f"battery reset level={bat['level_pct']}% status={bat['status']}",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "battery.reset", err)


@cli.group("session")
def cmd_session() -> None:
    """Run QA/game-testing capture sessions (video + vitals + crash/ANR bundle)."""


@cmd_session.command("start")
@click.argument("out_dir", type=click.Path(path_type=Path))
@click.option("--pkg", default=None, help="Target app package for gfxinfo, meminfo, and crash attribution.")
@click.option("--record", is_flag=True, help="Record MP4 video during the session.")
@click.option("--max-seconds", type=int, default=MAX_RECORD_SECONDS, show_default=True, help="Max recording seconds.")
@click.option("--bit-rate", type=int, default=4_000_000, show_default=True, help="Recording bitrate in bps.")
@click.option("--size", default=None, help="Recording WxH size.")
@click.pass_obj
def cmd_session_start(
    ctx: CliContext,
    out_dir: Path,
    pkg: str | None,
    record: bool,
    max_seconds: int,
    bit_rate: int,
    size: str | None,
) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = session_start(
                driver,
                out_dir=out_dir,
                pkg=pkg,
                record=record,
                max_seconds=max_seconds,
                bit_rate=bit_rate,
                size=size,
            )
        rec_note = " recording=on" if res["recording"] else ""
        pkg_note = f" pkg={pkg}" if pkg else ""
        msg = f"session started out={res['out_dir']}{pkg_note}{rec_note}"
        _emit_ok(ctx, "session.start", res, msg, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "session.start", err)


@cmd_session.command("status")
@click.pass_obj
def cmd_session_status(ctx: CliContext) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = session_status(driver)
        text = (
            f"active out={res['out_dir']} elapsed={res['elapsed_sec']}s recording={res['recording_active']}"
            if res["active"]
            else "inactive"
        )
        _emit_ok(ctx, "session.status", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "session.status", err)


@cmd_session.command("stop")
@click.argument("out_dir", type=click.Path(path_type=Path), required=False, default=None)
@click.pass_obj
def cmd_session_stop(ctx: CliContext, out_dir: Path | None) -> None:
    try:
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = session_stop(driver, out_dir_override=out_dir)
        _emit_ok(ctx, "session.stop", res, format_session_summary(res), device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "session.stop", err)


@cli.group("macro")
def cmd_macro() -> None:
    """Record CLI actions into a JSON macro and replay them with zero LLM turns."""


@cmd_macro.command("start")
@click.argument("out_path", type=click.Path(path_type=Path))
@click.option("--overwrite", is_flag=True, help="Overwrite output macro file if it already exists.")
@click.pass_obj
def cmd_macro_start(ctx: CliContext, out_path: Path, overwrite: bool) -> None:
    try:
        _, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = macro_start(store, out_path=out_path, overwrite=overwrite)
        _emit_ok(ctx, "macro.start", res, f"recording macro -> {res['output_path']}", device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "macro.start", err)


@cmd_macro.command("status")
@click.pass_obj
def cmd_macro_status(ctx: CliContext) -> None:
    try:
        _, dev, store, _ = _make_driver(ctx)
        res = macro_status(store)
        text = f"recording -> {res['output_path']} ({res['step_count']} steps)" if res["active"] else "inactive"
        _emit_ok(ctx, "macro.status", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "macro.status", err)


@cmd_macro.command("stop")
@click.option("--discard", is_flag=True, help="Discard recorded steps without writing the macro file.")
@click.option("--overwrite", is_flag=True, help="Allow overwriting destination file if created during recording.")
@click.option("--allow-truncated", is_flag=True, help="Allow saving even if steps past the 100-step cap were dropped.")
@click.pass_obj
def cmd_macro_stop(ctx: CliContext, discard: bool, overwrite: bool, allow_truncated: bool) -> None:
    try:
        _, dev, store, _ = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            res = macro_stop(store, discard=discard, overwrite=overwrite, allow_truncated=allow_truncated)
        text = (
            f"discarded macro ({res['step_count']} steps)"
            if discard
            else f"saved macro {res['output_path']} ({res['step_count']} steps)"
        )
        _emit_ok(ctx, "macro.stop", res, text, device=dev.serial)
    except PhontrolError as err:
        _emit_error(ctx, "macro.stop", err)


@cmd_macro.command("run")
@click.argument("path", type=click.Path(path_type=Path))
@click.option("--dry-run", is_flag=True, help="Validate and inspect macro steps without touching the device.")
@click.option("--continue-on-error", is_flag=True, help="Continue running remaining steps if one fails.")
@click.pass_obj
def cmd_macro_run(ctx: CliContext, path: Path, dry_run: bool, continue_on_error: bool) -> None:
    try:
        if dry_run:
            report, _ = macro_run(driver=None, path=path, dry_run=True)
            _emit_ok(
                ctx,
                "macro.run",
                report,
                f"dry-run ok: {report['step_count']} steps in {report['path']}",
                device=None,
            )
            return
        _, dev, store, driver = _make_driver(ctx)
        with store.lock(timeout=ctx.lock_timeout):
            report, exit_code = macro_run(
                driver=driver,
                path=path,
                dry_run=False,
                continue_on_error=continue_on_error,
            )
        if exit_code != 0:
            if ctx.as_json:
                click.echo(
                    json.dumps(
                        {
                            "ok": False,
                            "command": "macro.run",
                            "device": dev.serial,
                            "data": report,
                            "error": {
                                "code": "macro_failed",
                                "message": f"Macro had {report['failed']} failed step(s) out of {report['executed']}.",
                            },
                        },
                        ensure_ascii=False,
                    )
                )
            else:
                click.echo(
                    f"macro failed ({report['failed']}/{report['executed']} steps failed)",
                    err=True,
                )
            raise SystemExit(exit_code)
        _emit_ok(
            ctx,
            "macro.run",
            report,
            f"macro ok ({report['executed']}/{report['total']} steps)",
            device=dev.serial,
        )
    except PhontrolError as err:
        _emit_error(ctx, "macro.run", err)


@cli.command("shell", context_settings={"ignore_unknown_options": True})
@click.argument("command", nargs=-1, required=True)
@click.pass_obj
def cmd_shell(ctx: CliContext, command: tuple[str, ...]) -> None:
    """Run an unrestricted raw command via `adb shell` (explicit escape hatch)."""
    try:
        adb, dev, _, _ = _make_driver(ctx)
        raw_cmd = " ".join(command)
        proc = adb.shell_raw(dev.serial, raw_cmd, timeout=60.0, check=False)
        if ctx.as_json:
            if proc.returncode != 0:
                click.echo(
                    json.dumps(
                        {
                            "ok": False,
                            "command": "shell",
                            "device": dev.serial,
                            "error": {
                                "code": "shell_failed",
                                "message": f"Remote shell exited with status {proc.returncode}.",
                                "returncode": proc.returncode,
                                "stdout": proc.stdout,
                                "stderr": proc.stderr,
                            },
                        },
                        ensure_ascii=False,
                    )
                )
                raise SystemExit(EXIT_ERROR)
            _emit_ok(
                ctx,
                "shell",
                {"returncode": proc.returncode, "stdout": proc.stdout, "stderr": proc.stderr},
                "",
                device=dev.serial,
            )
        else:
            if proc.stdout:
                click.echo(proc.stdout, nl=False)
            if proc.stderr:
                click.echo(proc.stderr, err=True, nl=False)
            if proc.returncode != 0:
                raise SystemExit(proc.returncode)
    except PhontrolError as err:
        _emit_error(ctx, "shell", err)


def main() -> None:
    try:
        cli(standalone_mode=True)
    except KeyboardInterrupt:
        click.echo("Interrupted.", err=True)
        sys.exit(130)


if __name__ == "__main__":
    main()
