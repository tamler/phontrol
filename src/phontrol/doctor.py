from __future__ import annotations

import os
import shutil
import subprocess
import sys
from typing import Any

from phontrol.adb import AdbClient, resolve_adb_endpoint
from phontrol.driver import U2_IME_ID
from phontrol.errors import PhontrolError
from phontrol.ocr import detect_ocr_backend


def _check_item(name: str, status: str, detail: str, hint: str | None = None) -> dict[str, object]:
    item: dict[str, object] = {"name": name, "status": status, "detail": detail}
    if hint:
        item["hint"] = hint
    return item


def run_doctor(serial_flag: str | None = None) -> dict[str, Any]:
    """Run zero-mutation environment and device readiness checks."""
    checks: list[dict[str, object]] = []

    checks.append(
        _check_item(
            "python",
            "pass",
            f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro} ({sys.platform})",
        )
    )

    # 1. ADB endpoint configuration
    try:
        endpoint = resolve_adb_endpoint()
        checks.append(_check_item("adb_endpoint", "pass", f"{endpoint.host}:{endpoint.port}"))
    except PhontrolError as exc:
        endpoint = None
        checks.append(
            _check_item("adb_endpoint", "fail", exc.message, "Set ADB_SERVER_SOCKET=tcp:<host>:<port> or unset it.")
        )

    # 2. adb binary
    adb_bin = shutil.which("adb")
    adb_usable = False
    if adb_bin is None:
        hint = "brew install android-platform-tools" if sys.platform == "darwin" else "sudo apt install adb"
        checks.append(_check_item("adb", "fail", "adb not found on PATH", hint))
    else:
        try:
            proc = subprocess.run([adb_bin, "version"], capture_output=True, text=True, timeout=5.0, check=False)
        except (OSError, subprocess.TimeoutExpired) as exc:
            checks.append(_check_item("adb", "fail", f"adb version probe failed: {exc}"))
        else:
            if proc.returncode != 0:
                detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
                checks.append(_check_item("adb", "fail", f"adb version returned error: {detail}"))
            else:
                adb_usable = True
                first_line = (proc.stdout.splitlines()[0] if proc.stdout else "adb installed").strip()
                checks.append(_check_item("adb", "pass", f"{first_line} ({adb_bin})"))

    # 3. Connected devices & device readiness (read-only)
    if adb_usable and endpoint is not None:
        try:
            adb = AdbClient(endpoint=endpoint)
            devices = adb.list_devices(timeout=6.0)
            online = [d for d in devices if d.state == "device"]
            unauth = [d for d in devices if d.state == "unauthorized"]
            requested = (serial_flag or "").strip() or os.environ.get("PHONTROL_SERIAL", "").strip() or None
            if not devices:
                checks.append(
                    _check_item(
                        "devices",
                        "fail" if requested else "warn",
                        f"Requested device {requested!r} not found (no Android devices connected)"
                        if requested
                        else "No Android devices connected",
                        "Connect phone via USB-C, enable Developer options -> USB debugging, and tap Allow.",
                    )
                )
            elif not online and unauth:
                checks.append(
                    _check_item(
                        "devices",
                        "fail",
                        f"Unauthorized device(s): {', '.join(d.serial for d in unauth)}",
                        "Unlock the phone and tap 'Allow' on the USB debugging RSA prompt.",
                    )
                )
            elif not online:
                states = ", ".join(f"{d.serial}={d.state}" for d in devices)
                checks.append(
                    _check_item(
                        "devices",
                        "fail",
                        f"No online Android devices (attached: {states})",
                        "Reconnect USB cable or restart adb (`adb kill-server && adb start-server`).",
                    )
                )
            elif requested and not any(d.serial == requested for d in online):
                states = ", ".join(f"{d.serial}={d.state}" for d in devices)
                checks.append(
                    _check_item(
                        "devices",
                        "fail",
                        f"Requested device {requested!r} is not online (attached: {states})",
                    )
                )
            else:
                desc = ", ".join(f"{d.serial} ({d.model or d.product or d.state})" for d in online)
                checks.append(_check_item("devices", "pass", f"{len(online)} online: {desc}"))

                # Inspect the targeted or sole online device without mutating state.
                target_serial = requested or (online[0].serial if len(online) == 1 else None)
                if target_serial and any(d.serial == target_serial for d in online):
                    meta = adb.screen_meta(target_serial, timeout=6.0)
                    if meta["locked"]:
                        checks.append(
                            _check_item(
                                "screen_lock",
                                "warn",
                                f"{target_serial} is currently locked",
                                "Disable PIN/lock screen on dedicated automation phones for unattended runs.",
                            )
                        )
                    else:
                        checks.append(
                            _check_item(
                                "screen_lock",
                                "pass",
                                f"{target_serial} unlocked ({meta['width']}x{meta['height']})",
                            )
                        )

                    ime_list = adb.shell_args(target_serial, ["ime", "list", "-a", "-s"], timeout=5.0, check=False)
                    if U2_IME_ID in {line.strip() for line in ime_list.splitlines()}:
                        checks.append(_check_item("unicode_ime", "pass", f"{U2_IME_ID} installed"))
                    else:
                        checks.append(
                            _check_item(
                                "unicode_ime",
                                "warn",
                                f"{U2_IME_ID} not installed yet (auto-installs on first `phontrol type`)",
                            )
                        )
        except PhontrolError as exc:
            checks.append(_check_item("devices", "fail", exc.message))

    # 4. OCR backend
    ocr_info = detect_ocr_backend()
    if ocr_info["available"]:
        checks.append(_check_item("ocr", "pass", f"{ocr_info['backend']}: {ocr_info['detail']}"))
    else:
        checks.append(_check_item("ocr", "warn", str(ocr_info["detail"])))

    # 5. Optional media tools
    ffprobe = shutil.which("ffprobe")
    checks.append(
        _check_item(
            "ffprobe",
            "pass" if ffprobe else "warn",
            ffprobe or "not installed (optional, useful for inspecting recorded MP4 streams)",
        )
    )

    has_fail = any(c["status"] == "fail" for c in checks)
    has_warn = any(c["status"] == "warn" for c in checks)
    return {
        "healthy": not has_fail,
        "has_warnings": has_warn,
        "checks": checks,
    }
