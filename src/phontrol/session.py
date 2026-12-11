from __future__ import annotations

import re
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

from phontrol.adb import validate_package_name
from phontrol.diagnostics import fetch_package_logs, fetch_vitals
from phontrol.errors import PhontrolError, ValidationError
from phontrol.media import MAX_RECORD_SECONDS, record_start, record_status, record_stop, take_screenshot
from phontrol.state import atomic_write_json, atomic_write_text

if TYPE_CHECKING:
    from phontrol.driver import PhoneDriver

SYSTEM_CRASH_RE = re.compile(r"(?:FATAL EXCEPTION:|ANR in |Fatal signal \d+)")


def _scan_system_crashes(raw_logcat: str, max_lines: int = 300) -> list[str]:
    matched: list[str] = []
    capture_remaining = 0
    for line in raw_logcat.splitlines():
        if SYSTEM_CRASH_RE.search(line):
            matched.append(line)
            capture_remaining = 25
            continue
        if capture_remaining > 0:
            if any(tok in line for tok in ("AndroidRuntime", "ActivityManager", "DEBUG", "libc")):
                matched.append(line)
                capture_remaining -= 1
            else:
                capture_remaining = 0
    return matched[-max_lines:]


def session_start(
    driver: PhoneDriver,
    out_dir: Path,
    pkg: str | None = None,
    record: bool = False,
    max_seconds: int = MAX_RECORD_SECONDS,
    bit_rate: int = 4_000_000,
    size: str | None = None,
) -> dict[str, Any]:
    """Start a managed QA/game-testing capture session (baseline vitals, optional video, log window)."""
    existing = driver.store.load_session()
    if existing is not None:
        raise PhontrolError(
            "session_already_active",
            f"QA session is already active (out_dir={existing.get('out_dir')}). "
            "Run `phontrol session stop` before starting a new session.",
        )

    if pkg is not None:
        validate_package_name(pkg)
    if not (1 <= max_seconds <= MAX_RECORD_SECONDS):
        raise ValidationError("invalid_max_seconds", f"--max-seconds must be in 1..{MAX_RECORD_SECONDS}.")

    resolved_out = out_dir.expanduser().resolve()
    resolved_out.mkdir(parents=True, exist_ok=True)

    if pkg is not None:
        driver.adb.shell_args(driver.device.serial, ["dumpsys", "gfxinfo", pkg, "reset"], timeout=8.0, check=False)

    dev_epoch_raw = driver.adb.shell_args(driver.device.serial, ["date", "+%s"], timeout=5.0, check=False).strip()
    dev_start_epoch = int(dev_epoch_raw) if dev_epoch_raw.isdigit() else None
    host_start = time.time()

    baseline_vitals = fetch_vitals(driver.adb, driver.device.serial, pkg=pkg)
    atomic_write_json(resolved_out / "vitals_start.json", baseline_vitals)

    rec_info: dict[str, Any] | None = None
    if record:
        rec_info = record_start(
            adb=driver.adb,
            serial=driver.device.serial,
            store=driver.store,
            local_out=resolved_out / "video.mp4",
            time_limit=max_seconds,
            bit_rate=bit_rate,
            size=size,
            overwrite=True,
        )

    journal: dict[str, Any] = {
        "out_dir": str(resolved_out),
        "package": pkg,
        "record": record,
        "started_at": host_start,
        "device_start_epoch": dev_start_epoch,
    }
    driver.store.save_session(journal)

    return {
        "started": True,
        "out_dir": str(resolved_out),
        "package": pkg,
        "recording": rec_info is not None,
        "started_at": host_start,
    }


def session_status(driver: PhoneDriver) -> dict[str, Any]:
    journal = driver.store.load_session()
    if journal is None:
        return {"active": False}
    started_at = float(journal.get("started_at", time.time()))
    rec = record_status(driver.adb, driver.device.serial, driver.store)
    return {
        "active": True,
        "out_dir": journal.get("out_dir"),
        "package": journal.get("package"),
        "record_requested": bool(journal.get("record", False)),
        "recording_active": rec.get("status") == "running",
        "recording_status": rec.get("status"),
        "elapsed_sec": round(max(0.0, time.time() - started_at), 2),
    }


def session_stop(driver: PhoneDriver, out_dir_override: Path | None = None) -> dict[str, Any]:
    """Stop active QA session and write structured crash, vitals, screen, and video artifacts."""
    journal = driver.store.load_session()
    if journal is None:
        raise PhontrolError("no_active_session", "No active QA session. Start one with `phontrol session start`.")

    out_dir = (out_dir_override or Path(str(journal["out_dir"]))).expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    pkg: str | None = journal.get("package")
    record_requested = bool(journal.get("record", False))
    started_at = float(journal.get("started_at", time.time()))
    elapsed_sec = max(1.0, time.time() - started_at)

    warnings: list[str] = []
    artifacts: dict[str, str | None] = {
        "summary": str(out_dir / "summary.json"),
        "vitals": str(out_dir / "vitals.json"),
        "logs": str(out_dir / "logs.txt"),
        "crashes": str(out_dir / "crashes.json"),
        "last_screen": None,
        "last_screenshot": None,
        "video": None,
    }

    # 1. Stop recording if requested.
    video_info: dict[str, Any] | None = None
    if record_requested:
        try:
            video_info = record_stop(
                driver.adb,
                driver.device.serial,
                driver.store,
                out_override=out_dir / "video.mp4",
                overwrite=True,
            )
            artifacts["video"] = str(video_info["path"])
        except PhontrolError as exc:
            warnings.append(f"record_stop failed: {exc.message}")

    # 2. Final vitals (including gfxinfo FPS/jank + meminfo when pkg is set).
    final_vitals: dict[str, Any] = {}
    try:
        final_vitals = fetch_vitals(driver.adb, driver.device.serial, pkg=pkg)
        atomic_write_json(out_dir / "vitals.json", final_vitals)
    except PhontrolError as exc:
        warnings.append(f"vitals failed: {exc.message}")
        atomic_write_json(out_dir / "vitals.json", {"error": exc.message})

    # 3. Logs + crash/ANR report.
    crash_entries: list[dict[str, Any]] = []
    anr_entries: list[dict[str, Any]] = []
    log_lines: list[str] = []
    logs_collected = False
    try:
        since_sec = int(elapsed_sec) + 5
        if pkg:
            log_data = fetch_package_logs(
                driver.adb,
                driver.device.serial,
                pkg=pkg,
                since_seconds=since_sec,
                max_lines=500,
                min_level="I",
            )
            log_lines = [str(entry["line"]) for entry in log_data["entries"]]
            # Dedicated crash_only scan ensures crashes/ANRs are never evicted by >500 normal log lines.
            crash_data = fetch_package_logs(
                driver.adb,
                driver.device.serial,
                pkg=pkg,
                since_seconds=since_sec,
                max_lines=500,
                crash_only=True,
            )
            for entry in crash_data["entries"]:
                if entry["attribution"] == "crash_block":
                    crash_entries.append(entry)
                elif entry["attribution"] == "anr_block":
                    anr_entries.append(entry)
        else:
            args = ["logcat", "-d", "-v", "threadtime", "-b", "main,system,crash"]
            dev_start = journal.get("device_start_epoch")
            if isinstance(dev_start, int) and dev_start > 0:
                args.extend(["-T", f"{max(0, dev_start - 2)}.000"])
            raw_log = driver.adb.shell_args(driver.device.serial, args, timeout=15.0, check=True)
            log_lines = raw_log.splitlines()[-500:]
            for line in _scan_system_crashes(raw_log):
                entry = {"line": line}
                if "ANR in " in line:
                    anr_entries.append(entry)
                else:
                    crash_entries.append(entry)
        logs_collected = True
    except PhontrolError as exc:
        warnings.append(f"logs failed: {exc.message}")

    atomic_write_text(out_dir / "logs.txt", ("\n".join(log_lines) + "\n") if log_lines else "")
    atomic_write_json(
        out_dir / "crashes.json",
        {
            "package": pkg,
            "crash_lines": len(crash_entries),
            "anr_lines": len(anr_entries),
            "crashes": crash_entries,
            "anrs": anr_entries,
        },
    )

    # 4. Best-effort final UI snapshot & screenshot.
    try:
        screen_data = driver.capture_screen(diff=False, ocr_mode="off")
        screen_path = out_dir / "last_screen.txt"
        atomic_write_text(screen_path, str(screen_data["rendered"]) + "\n")
        artifacts["last_screen"] = str(screen_path)
    except PhontrolError as exc:
        warnings.append(f"last_screen failed: {exc.message}")

    try:
        shot_path = out_dir / "last_screen.png"
        take_screenshot(driver.adb, driver.device.serial, out_path=shot_path, raw=True)
        artifacts["last_screenshot"] = str(shot_path)
    except PhontrolError as exc:
        warnings.append(f"last_screenshot failed: {exc.message}")

    has_crash = bool(crash_entries or anr_entries)
    if has_crash:
        final_status = "crash_detected"
    elif not logs_collected:
        final_status = "incomplete"
    else:
        final_status = "ok"
    summary: dict[str, Any] = {
        "status": final_status,
        "logs_collected": logs_collected,
        "out_dir": str(out_dir),
        "package": pkg,
        "duration_sec": round(elapsed_sec, 2),
        "crash_lines": len(crash_entries),
        "anr_lines": len(anr_entries),
        "log_lines": len(log_lines),
        "memory": final_vitals.get("memory"),
        "gfxinfo": final_vitals.get("gfxinfo"),
        "battery": final_vitals.get("battery"),
        "video": video_info,
        "artifacts": artifacts,
        "warnings": warnings,
    }
    atomic_write_json(out_dir / "summary.json", summary)
    driver.store.clear_session()
    return summary


def format_session_summary(summary: dict[str, Any]) -> str:
    lines = [
        f"session {summary['status']} duration={summary['duration_sec']}s out={summary['out_dir']}",
        f"crashes={summary['crash_lines']} anrs={summary['anr_lines']} logs={summary['log_lines']}",
    ]
    gfx = summary.get("gfxinfo")
    if isinstance(gfx, dict) and gfx.get("available"):
        lines.append(
            f"gfx frames={gfx.get('total_frames')} janky={gfx.get('janky_frames')} ({gfx.get('janky_pct')}%) "
            f"p90={gfx.get('p90_ms')}ms p99={gfx.get('p99_ms')}ms"
        )
    mem = summary.get("memory")
    if isinstance(mem, dict) and mem.get("available"):
        lines.append(f"memory pss={mem.get('total_pss_kb')}KB")
    if summary.get("warnings"):
        lines.append("warnings: " + "; ".join(str(w) for w in summary["warnings"]))
    return "\n".join(lines)
