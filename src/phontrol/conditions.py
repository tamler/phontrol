from __future__ import annotations

import re
from typing import Any

from phontrol.adb import AdbClient
from phontrol.errors import ValidationError

NET_MODES = frozenset({"wifi-on", "wifi-off", "data-on", "data-off", "offline", "online", "reset"})
BATTERY_STATUS_MAP: dict[str, int] = {
    "charging": 2,
    "discharging": 3,
    "not-charging": 4,
    "full": 5,
}
BATTERY_STATUS_NAMES: dict[int, str] = {
    1: "unknown",
    2: "charging",
    3: "discharging",
    4: "not-charging",
    5: "full",
}


def net_status(adb: AdbClient, serial: str, timeout: float = 8.0) -> dict[str, Any]:
    """Read current Wi-Fi, mobile data, airplane mode, and wlan0 IP state."""
    ap = adb.shell_args(serial, ["settings", "get", "global", "airplane_mode_on"], timeout=timeout, check=False).strip()
    wifi = adb.shell_args(serial, ["settings", "get", "global", "wifi_on"], timeout=timeout, check=False).strip()
    data = adb.shell_args(serial, ["settings", "get", "global", "mobile_data"], timeout=timeout, check=False).strip()
    ip_out = adb.shell_args(serial, ["ip", "-f", "inet", "addr", "show", "wlan0"], timeout=timeout, check=False)
    ip_m = re.search(r"inet\s+(\d+\.\d+\.\d+\.\d+)/", ip_out)
    return {
        "airplane_mode": ap == "1",
        "wifi_enabled": wifi in ("1", "2"),
        "mobile_data_enabled": data == "1",
        "wifi_ip": ip_m.group(1) if ip_m else None,
        "raw": {"airplane_mode_on": ap, "wifi_on": wifi, "mobile_data": data},
    }


def _is_wireless_serial(serial: str) -> bool:
    """Detect TCP/IP (`ip:port`) and mDNS ADB TLS (`adb-..._adb-tls-..._tcp`) wireless serials."""
    low = serial.lower()
    return ":" in serial or "._adb-tls-" in low or low.endswith("._tcp") or low.startswith("adb-")


def net_set(
    adb: AdbClient,
    serial: str,
    mode: str,
    force: bool = False,
    timeout: float = 10.0,
) -> dict[str, Any]:
    """Toggle Wi-Fi, mobile data, or offline/airplane mode via non-root ADB shell commands."""
    cleaned = mode.strip().lower()
    if cleaned not in NET_MODES:
        raise ValidationError(
            "invalid_net_mode",
            f"Invalid net mode {mode!r}; expected one of {', '.join(sorted(NET_MODES))}.",
        )
    if _is_wireless_serial(serial) and cleaned in ("wifi-off", "offline") and not force:
        raise ValidationError(
            "wifi_adb_guard",
            f"Refusing to run net {cleaned!r} over wireless ADB ({serial}) because it will drop your ADB connection. "
            "Pass --force to override.",
        )

    commands_run: list[str] = []
    if cleaned == "wifi-on":
        adb.shell_args(serial, ["svc", "wifi", "enable"], timeout=timeout)
        commands_run.append("svc wifi enable")
    elif cleaned == "wifi-off":
        adb.shell_args(serial, ["svc", "wifi", "disable"], timeout=timeout)
        commands_run.append("svc wifi disable")
    elif cleaned == "data-on":
        adb.shell_args(serial, ["svc", "data", "enable"], timeout=timeout)
        commands_run.append("svc data enable")
    elif cleaned == "data-off":
        adb.shell_args(serial, ["svc", "data", "disable"], timeout=timeout)
        commands_run.append("svc data disable")
    elif cleaned == "offline":
        ap_out = adb.shell_args(
            serial, ["cmd", "connectivity", "airplane-mode", "enable"], timeout=timeout, check=False
        )
        if "unknown" in ap_out.lower() or "error" in ap_out.lower() or "not found" in ap_out.lower():
            adb.shell_args(serial, ["svc", "wifi", "disable"], timeout=timeout, check=False)
            adb.shell_args(serial, ["svc", "data", "disable"], timeout=timeout, check=False)
            commands_run.extend(["svc wifi disable", "svc data disable"])
        else:
            commands_run.append("cmd connectivity airplane-mode enable")
            adb.shell_args(serial, ["svc", "wifi", "disable"], timeout=timeout, check=False)
            adb.shell_args(serial, ["svc", "data", "disable"], timeout=timeout, check=False)
            commands_run.extend(["svc wifi disable", "svc data disable"])
    elif cleaned in ("online", "reset"):
        adb.shell_args(serial, ["cmd", "connectivity", "airplane-mode", "disable"], timeout=timeout, check=False)
        adb.shell_args(serial, ["svc", "wifi", "enable"], timeout=timeout, check=False)
        adb.shell_args(serial, ["svc", "data", "enable"], timeout=timeout, check=False)
        commands_run.extend(["cmd connectivity airplane-mode disable", "svc wifi enable", "svc data enable"])

    status = net_status(adb, serial, timeout=timeout)
    return {
        "mode": cleaned,
        "commands": commands_run,
        "status": status,
    }


def parse_battery_dumpsys(raw: str) -> dict[str, Any]:
    def _int(pattern: str) -> int | None:
        m = re.search(pattern, raw)
        return int(m.group(1)) if m else None

    def _bool(pattern: str) -> bool | None:
        m = re.search(pattern, raw)
        return (m.group(1) == "true") if m else None

    status_code = _int(r"status:\s*(\d+)")
    temp_raw = _int(r"temperature:\s*(-?\d+)")
    return {
        "level_pct": _int(r"level:\s*(\d+)"),
        "scale": _int(r"scale:\s*(\d+)"),
        "status_code": status_code,
        "status": BATTERY_STATUS_NAMES.get(status_code, "unknown") if status_code is not None else "unknown",
        "temp_c": round(temp_raw / 10.0, 1) if temp_raw is not None else None,
        "ac_powered": _bool(r"AC powered:\s*(true|false)"),
        "usb_powered": _bool(r"USB powered:\s*(true|false)"),
        "wireless_powered": _bool(r"Wireless powered:\s*(true|false)"),
        "present": _bool(r"present:\s*(true|false)"),
    }


def battery_status(adb: AdbClient, serial: str, timeout: float = 8.0) -> dict[str, Any]:
    raw = adb.shell_args(serial, ["dumpsys", "battery"], timeout=timeout)
    return parse_battery_dumpsys(raw)


def battery_set(
    adb: AdbClient,
    serial: str,
    level: int | None = None,
    status: str | None = None,
    unplug: bool = False,
    timeout: float = 8.0,
) -> dict[str, Any]:
    """Mock Android battery level/charging state for QA testing (zero root)."""
    if level is None and status is None and not unplug:
        raise ValidationError(
            "missing_battery_option",
            "Specify at least one of --level, --status, or --unplug (or use `battery reset`).",
        )
    if level is not None and not (0 <= level <= 100):
        raise ValidationError("invalid_battery_level", f"--level must be between 0 and 100, got {level}.")
    status_code: int | None = None
    if status is not None:
        cleaned = status.strip().lower()
        if cleaned not in BATTERY_STATUS_MAP:
            raise ValidationError(
                "invalid_battery_status",
                f"Invalid --status {status!r}; expected one of {', '.join(sorted(BATTERY_STATUS_MAP))}.",
            )
        status_code = BATTERY_STATUS_MAP[cleaned]

    if unplug:
        adb.shell_args(serial, ["dumpsys", "battery", "unplug"], timeout=timeout)
    if level is not None:
        adb.shell_args(serial, ["dumpsys", "battery", "set", "level", str(level)], timeout=timeout)
    if status_code is not None:
        adb.shell_args(serial, ["dumpsys", "battery", "set", "status", str(status_code)], timeout=timeout)

    state = battery_status(adb, serial, timeout=timeout)
    return {
        "mocked": True,
        "requested": {"level": level, "status": status, "unplug": unplug},
        "battery": state,
    }


def battery_reset(adb: AdbClient, serial: str, timeout: float = 8.0) -> dict[str, Any]:
    """Restore real hardware battery telemetry after `battery set`."""
    adb.shell_args(serial, ["dumpsys", "battery", "reset"], timeout=timeout)
    state = battery_status(adb, serial, timeout=timeout)
    return {
        "reset": True,
        "battery": state,
    }
