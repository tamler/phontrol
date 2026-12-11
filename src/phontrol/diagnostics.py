from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Any

from phontrol.adb import AdbClient, validate_package_name

LOGCAT_LINE_RE = re.compile(
    r"^(?P<ts>\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\.\d{3})\s+"
    r"(?P<pid>\d+)\s+(?P<tid>\d+)\s+(?P<level>[VDIWEF])\s+"
    r"(?P<tag>[^:]+?)\s*:\s?(?P<msg>.*)$"
)
LEVEL_ORDER = {"V": 0, "D": 1, "I": 2, "W": 3, "E": 4, "F": 5}


@dataclass(frozen=True)
class LogEntry:
    line: str
    attribution: str  # crash_block | anr_block | pid_match | pkg_mention
    level: str
    tag: str
    pid: int | None

    def to_dict(self) -> dict[str, object]:
        return {
            "attribution": self.attribution,
            "level": self.level,
            "tag": self.tag,
            "pid": self.pid,
            "line": self.line,
        }


def find_package_pids(adb: AdbClient, serial: str, pkg: str, timeout: float = 8.0) -> set[int]:
    """Return live PIDs for `<pkg>` and all `<pkg>:*` subprocesses."""
    validate_package_name(pkg)
    out = adb.shell_args(serial, ["ps", "-A", "-o", "PID,NAME"], timeout=timeout, check=False)
    pids: set[int] = set()
    for line in out.splitlines():
        parts = line.strip().split()
        if len(parts) < 2 or not parts[0].isdigit():
            continue
        pid = int(parts[0])
        proc_name = parts[-1]
        if proc_name == pkg or proc_name.startswith(pkg + ":"):
            pids.add(pid)
    return pids


def filter_logcat_lines(
    raw_logcat: str,
    pkg: str,
    live_pids: set[int],
    min_level: str = "I",
    crash_only: bool = False,
    strict_attribution: bool = False,
    max_lines: int = 120,
) -> tuple[list[LogEntry], bool]:
    """Attribute logcat lines to a package across live PIDs, crash blocks, and ANR blocks."""
    min_rank = LEVEL_ORDER.get(min_level.upper(), 2)
    matched: list[LogEntry] = []

    in_crash_pid: int | None = None
    in_anr_pid: int | None = None
    pending_crash_header: tuple[int, str, str, str] | None = None

    for raw_line in raw_logcat.splitlines():
        m = LOGCAT_LINE_RE.match(raw_line)
        if not m:
            continue
        pid = int(m.group("pid"))
        level = m.group("level")
        tag = m.group("tag").strip()
        msg = m.group("msg")

        # Track AndroidRuntime crash blocks across processes (even dead PIDs).
        if tag == "AndroidRuntime" and "FATAL EXCEPTION:" in msg:
            pending_crash_header = (pid, level, tag, raw_line)
            in_crash_pid = None
            continue

        if pending_crash_header is not None and pid == pending_crash_header[0] and tag == "AndroidRuntime":
            if f"Process: {pkg}" in msg and (
                f"Process: {pkg}," in msg or f"Process: {pkg}:" in msg or msg.endswith(f"Process: {pkg}")
            ):
                in_crash_pid = pid
                matched.append(
                    LogEntry(
                        line=pending_crash_header[3],
                        attribution="crash_block",
                        level=pending_crash_header[1],
                        tag=pending_crash_header[2],
                        pid=pid,
                    )
                )
                matched.append(LogEntry(line=raw_line, attribution="crash_block", level=level, tag=tag, pid=pid))
                pending_crash_header = None
                continue
            pending_crash_header = None

        if in_crash_pid is not None:
            if pid == in_crash_pid and tag == "AndroidRuntime":
                matched.append(LogEntry(line=raw_line, attribution="crash_block", level=level, tag=tag, pid=pid))
                continue
            in_crash_pid = None

        # Track ActivityManager ANR blocks logged under system_server PID with exact package boundary.
        if tag == "ActivityManager" and re.search(rf"ANR in {re.escape(pkg)}(?:$|\s|\(|:)", msg):
            in_anr_pid = pid
            matched.append(LogEntry(line=raw_line, attribution="anr_block", level=level, tag=tag, pid=pid))
            continue

        if in_anr_pid is not None:
            if (
                pid == in_anr_pid
                and tag == "ActivityManager"
                and (
                    msg.startswith("PID:")
                    or msg.startswith("Reason:")
                    or msg.startswith("Load:")
                    or msg.startswith("CPU usage")
                    or msg.startswith("  ")
                )
            ):
                matched.append(LogEntry(line=raw_line, attribution="anr_block", level=level, tag=tag, pid=pid))
                continue
            in_anr_pid = None

        if crash_only:
            continue

        if LEVEL_ORDER.get(level, 0) < min_rank:
            continue

        if pid in live_pids:
            matched.append(LogEntry(line=raw_line, attribution="pid_match", level=level, tag=tag, pid=pid))
        elif not strict_attribution and re.search(rf"(?<![A-Za-z0-9_.]){re.escape(pkg)}(?![A-Za-z0-9_.])", msg):
            matched.append(LogEntry(line=raw_line, attribution="pkg_mention", level=level, tag=tag, pid=pid))

    truncated = len(matched) > max_lines
    if truncated:
        matched = matched[-max_lines:]
    return matched, truncated


def fetch_package_logs(
    adb: AdbClient,
    serial: str,
    pkg: str,
    since_seconds: int | None = 60,
    max_lines: int = 120,
    min_level: str = "I",
    crash_only: bool = False,
    strict_attribution: bool = False,
    timeout: float = 15.0,
) -> dict[str, Any]:
    validate_package_name(pkg)
    live_pids = find_package_pids(adb, serial, pkg, timeout=min(timeout, 6.0))
    args = ["logcat", "-d", "-v", "threadtime", "-b", "main,system,crash"]
    if since_seconds is not None and since_seconds > 0:
        dev_ts = adb.shell_args(serial, ["date", "+%s"], timeout=5.0, check=False).strip()
        if dev_ts.isdigit():
            start_epoch = max(0, int(dev_ts) - since_seconds)
            args.extend(["-T", f"{start_epoch}.000"])
    raw = adb.shell_args(serial, args, timeout=timeout, check=False)
    entries, truncated = filter_logcat_lines(
        raw_logcat=raw,
        pkg=pkg,
        live_pids=live_pids,
        min_level=min_level,
        crash_only=crash_only,
        strict_attribution=strict_attribution,
        max_lines=max_lines,
    )
    return {
        "package": pkg,
        "live_pids": sorted(live_pids),
        "count": len(entries),
        "truncated": truncated,
        "note": "pid_match uses current live PIDs and is best-effort across historical PID reuse.",
        "entries": [e.to_dict() for e in entries],
    }


def parse_gfxinfo(raw: str) -> dict[str, Any]:
    total_m = re.search(r"Total frames rendered:\s*(\d+)", raw)
    janky_m = re.search(r"Janky frames:\s*(\d+)\s*\(([\d.]+)%\)", raw)
    p50_m = re.search(r"50th percentile:\s*(\d+)ms", raw)
    p90_m = re.search(r"90th percentile:\s*(\d+)ms", raw)
    p95_m = re.search(r"95th percentile:\s*(\d+)ms", raw)
    p99_m = re.search(r"99th percentile:\s*(\d+)ms", raw)
    if not total_m or int(total_m.group(1)) == 0:
        return {
            "available": False,
            "reason": "No HWUI frame data (app idle, or renders via SurfaceView/Vulkan/OpenGL game surface).",
        }
    return {
        "available": True,
        "total_frames": int(total_m.group(1)),
        "janky_frames": int(janky_m.group(1)) if janky_m else None,
        "janky_pct": float(janky_m.group(2)) if janky_m else None,
        "p50_ms": int(p50_m.group(1)) if p50_m else None,
        "p90_ms": int(p90_m.group(1)) if p90_m else None,
        "p95_ms": int(p95_m.group(1)) if p95_m else None,
        "p99_ms": int(p99_m.group(1)) if p99_m else None,
    }


def fetch_vitals(adb: AdbClient, serial: str, pkg: str | None = None, timeout: float = 12.0) -> dict[str, Any]:
    bat_raw = adb.shell_args(serial, ["dumpsys", "battery"], timeout=timeout, check=False)
    level_m = re.search(r"level:\s*(\d+)", bat_raw)
    temp_m = re.search(r"temperature:\s*(-?\d+)", bat_raw)
    usb_m = re.search(r"USB powered:\s*(true|false)", bat_raw)
    ac_m = re.search(r"AC powered:\s*(true|false)", bat_raw)

    battery: dict[str, Any] = {
        "level_pct": int(level_m.group(1)) if level_m else None,
        "temp_c": round(int(temp_m.group(1)) / 10.0, 1) if temp_m else None,
        "usb_powered": (usb_m.group(1) == "true") if usb_m else None,
        "ac_powered": (ac_m.group(1) == "true") if ac_m else None,
    }

    therm_raw = adb.shell_raw(
        serial,
        "for z in /sys/class/thermal/thermal_zone*; do "
        "t=$(cat $z/type 2>/dev/null); v=$(cat $z/temp 2>/dev/null); "
        'if [ -n "$t" ] && [ -n "$v" ]; then echo "$t=$v"; fi; done | head -n 8',
        timeout=6.0,
    ).stdout
    thermal_zones: dict[str, float] = {}
    for line in therm_raw.splitlines():
        if "=" not in line:
            continue
        k, v = line.split("=", 1)
        v = v.strip()
        if v.lstrip("-").isdigit():
            val = float(v)
            if abs(val) > 200:
                val = round(val / 1000.0, 1)
            thermal_zones[k.strip()] = val

    meta = adb.screen_meta(serial, timeout=timeout)
    result: dict[str, Any] = {
        "display": meta,
        "battery": battery,
        "thermal": {"available": bool(thermal_zones), "zones_c": thermal_zones},
    }

    if pkg:
        validate_package_name(pkg)
        mem_raw = adb.shell_args(serial, ["dumpsys", "meminfo", pkg], timeout=timeout, check=False)
        pss_m = re.search(r"TOTAL(?:\s+PSS)?:\s*(\d+)", mem_raw)
        if "No process found" in mem_raw or not pss_m:
            result["memory"] = {"available": False, "reason": "not_running"}
        else:
            result["memory"] = {"available": True, "total_pss_kb": int(pss_m.group(1))}

        gfx_raw = adb.shell_args(serial, ["dumpsys", "gfxinfo", pkg], timeout=timeout, check=False)
        result["gfxinfo"] = parse_gfxinfo(gfx_raw)

    return result
