from __future__ import annotations

import io
import json
from pathlib import Path
from typing import Any

import pytest
from click.testing import CliRunner
from PIL import Image, ImageDraw

from phontrol.adb import AdbEndpoint, ResolvedDevice
from phontrol.batch import execute_batch, parse_batch_document
from phontrol.cli import cli
from phontrol.conditions import battery_reset, battery_set, battery_status, net_set, net_status
from phontrol.driver import PhoneDriver
from phontrol.errors import PhontrolError, ValidationError, WaitTimeoutError
from phontrol.intents import share_content
from phontrol.macro import macro_record_step, macro_run, macro_start, macro_status, macro_stop
from phontrol.media import take_screenshot
from phontrol.notifications import NotificationItem, extract_otp_from_items, extract_otp_from_text, wait_for_otp
from phontrol.popups import dismiss_popups, find_popup_action
from phontrol.screen import Element, Rect
from phontrol.session import session_start, session_status, session_stop
from phontrol.state import DeviceStateStore
from phontrol.vision import (
    draw_annotations,
    draw_grid_overlay,
    find_template_in_image,
    parse_crop_rect,
    parse_scales,
)


def _png_bytes(img: Image.Image) -> bytes:
    buf = io.BytesIO()
    img.save(buf, format="PNG")
    return buf.getvalue()


class FakeProc:
    def __init__(self, stdout: str = "", stderr: str = "", returncode: int = 0) -> None:
        self.stdout = stdout
        self.stderr = stderr
        self.returncode = returncode


class MockAdb:
    def __init__(
        self,
        serial: str = "SER123456789",
        frames: list[bytes] | None = None,
        shell_handler: Any = None,
    ) -> None:
        self.serial = serial
        self.endpoint = AdbEndpoint(host="127.0.0.1", port=5037)
        self.frames = list(frames or [])
        self.frame_idx = 0
        self.calls: list[list[str]] = []
        self.pushed: list[tuple[Path, str]] = []
        self.shell_handler = shell_handler
        self.meta: dict[str, object] = {
            "width": 720,
            "height": 1560,
            "physical_width": 720,
            "physical_height": 1560,
            "rotation": 0,
            "app_pkg": "com.example.app",
            "focus_window": "com.example.app/.MainActivity",
            "awake": True,
            "locked": False,
        }

    def screen_meta(self, serial: str, timeout: float = 8.0) -> dict[str, object]:
        return dict(self.meta)

    def shell_args(self, serial: str, args: list[str], timeout: float = 15.0, check: bool = True) -> str:
        self.calls.append(list(args))
        if self.shell_handler is not None:
            out = self.shell_handler(args)
            if out is not None:
                return str(out)
        if args[:2] == ["date", "+%s"]:
            return "1700000100\n"
        if args[:2] == ["dumpsys", "battery"] and len(args) == 2:
            return (
                "Current Battery Service state:\n"
                "  AC powered: false\n"
                "  USB powered: true\n"
                "  Wireless powered: false\n"
                "  status: 2\n"
                "  present: true\n"
                "  level: 82\n"
                "  scale: 100\n"
                "  temperature: 315\n"
            )
        if args[:2] == ["dumpsys", "gfxinfo"]:
            return (
                "Total frames rendered: 120\n"
                "Janky frames: 6 (5.00%)\n"
                "50th percentile: 8ms\n"
                "90th percentile: 14ms\n"
                "95th percentile: 18ms\n"
                "99th percentile: 24ms\n"
            )
        if args[:2] == ["dumpsys", "meminfo"]:
            return "TOTAL PSS:   145000\n"
        if args[:2] == ["ps", "-A"]:
            return "PID NAME\n4242 com.example.app\n"
        return ""

    def shell_raw(self, serial: str, cmd: str, timeout: float = 15.0, check: bool = True) -> FakeProc:
        self.calls.append(["shell_raw", cmd])
        if "test -e" in cmd:
            return FakeProc(stdout="NO\n")
        return FakeProc(stdout="")

    def run(
        self,
        args: list[str],
        serial: str | None = None,
        timeout: float = 15.0,
        check: bool = True,
    ) -> FakeProc:
        self.calls.append(list(args))
        if self.shell_handler is not None:
            out = self.shell_handler(args)
            if isinstance(out, FakeProc):
                return out
            if out is not None:
                return FakeProc(stdout=str(out))
        return FakeProc(stdout="")

    def run_bytes(self, args: list[str], serial: str | None = None, timeout: float = 15.0) -> bytes:
        self.calls.append(list(args))
        if not self.frames:
            img = Image.new("RGB", (720, 1560), (40, 50, 60))
            return _png_bytes(img)
        idx = min(self.frame_idx, len(self.frames) - 1)
        self.frame_idx += 1
        return self.frames[idx]

    def push_file(self, serial: str, local_path: Path, remote_path: str, timeout: float = 60.0) -> None:
        self.pushed.append((local_path, remote_path))


def _make_driver(tmp_path: Path, adb: MockAdb, xml: str = "<hierarchy rotation='0'></hierarchy>") -> PhoneDriver:
    dev = ResolvedDevice(
        serial=adb.serial,
        device_key="devkey_test",
        hardware_serial="HW123",
        hardware_id_available=True,
        endpoint=adb.endpoint,
    )
    store = DeviceStateStore(tmp_path / "state", dev.device_key)
    driver = PhoneDriver(adb=adb, device=dev, store=store)  # type: ignore[arg-type]
    driver.dump_hierarchy_xml = lambda timeout=10.0: xml  # type: ignore[method-assign]
    return driver


# --- Vision: crop, grid, annotations, template matching ---


def test_parse_crop_and_scales_validation() -> None:
    assert parse_crop_rect("10,20,100,200", 720, 1560) == (10, 20, 110, 220)
    assert parse_crop_rect("700,1500,100,200", 720, 1560) == (700, 1500, 720, 1560)
    with pytest.raises(ValidationError):
        parse_crop_rect("10,20,0,50", 720, 1560)
    with pytest.raises(ValidationError):
        parse_crop_rect("800,10,50,50", 720, 1560)
    with pytest.raises(ValidationError):
        parse_crop_rect("1,2,3", 720, 1560)

    assert parse_scales("0.8, 1.0, 1.2") == (0.8, 1.0, 1.2)
    with pytest.raises(ValidationError):
        parse_scales("0.1")
    with pytest.raises(ValidationError):
        parse_scales("1,1,1,1,1,1")


def test_grid_annotations_and_shot_overlays(tmp_path: Path) -> None:
    img = Image.new("RGB", (720, 1560), (20, 30, 45))
    gridded = draw_grid_overlay(img, step=200)
    assert gridded.size == (720, 1560)

    elems = [
        Element(
            role="button",
            label="Play",
            bounds=Rect(100, 200, 200, 80),
            states=["clickable"],
            source="tree",
            resource_id="id/play",
            ref="1.1",
        ),
        Element(
            role="text",
            label="SCORE",
            bounds=Rect(100, 50, 150, 40),
            states=[],
            source="ocr",
        ),
    ]
    annotated, ann_list = draw_annotations(img, elems)
    assert annotated.size == (720, 1560)
    assert len(ann_list) == 2
    assert ann_list[0]["tag"] == "1.1"
    assert ann_list[1]["tag"] == "O1"

    adb = MockAdb(frames=[_png_bytes(img)])
    out = tmp_path / "shot.png"
    res = take_screenshot(adb, adb.serial, out, max_dim=0, crop="50,50,400,400", grid=True, annotate_elements=elems)
    assert out.exists()
    assert res.image_width == 400 and res.image_height == 400
    assert res.crop_box == (50, 50, 450, 450)
    assert res.grid is True
    assert res.annotations is not None and len(res.annotations) == 2

    with pytest.raises(ValidationError):
        take_screenshot(adb, adb.serial, out, raw=True, grid=True)


def test_find_template_exact_crop_and_miss(tmp_path: Path) -> None:
    scene = Image.new("RGB", (360, 640), (18, 22, 34))
    draw = ImageDraw.Draw(scene)
    for y in range(20, 600, 90):
        draw.rectangle([20, y, 340, y + 35], fill=(35, 42, 60))
    # Distinct target icon at (210, 390, 266, 446)
    draw.ellipse([210, 390, 266, 446], fill=(52, 211, 153), outline=(255, 255, 255), width=3)
    draw.polygon([(230, 404), (230, 432), (254, 418)], fill=(12, 18, 30))

    tpl_path = tmp_path / "icon.png"
    scene.crop((210, 390, 266, 446)).save(tpl_path)

    hit = find_template_in_image(scene, tpl_path, threshold=0.9)
    assert hit["found"] is True
    assert hit["score"] >= 0.99
    assert hit["bounds"] == [210, 390, 266, 446]
    assert hit["center"] == [238, 418]

    # Cropped search preserves full device coordinates.
    crop_hit = find_template_in_image(scene, tpl_path, threshold=0.9, crop="180,360,140,140")
    assert crop_hit["found"] is True
    assert crop_hit["center"] == [238, 418]

    # Unrelated template misses.
    other = Image.new("RGB", (56, 56), (10, 10, 10))
    od = ImageDraw.Draw(other)
    for i in range(0, 56, 7):
        od.line([(0, i), (56, i)], fill=(250, 250, 250), width=2)
    miss_tpl = tmp_path / "stripes.png"
    other.save(miss_tpl)
    miss = find_template_in_image(scene, miss_tpl, threshold=0.85)
    assert miss["found"] is False


def test_driver_hold_find_image_and_wait_change(tmp_path: Path) -> None:
    frame_a = Image.new("RGB", (200, 300), (25, 25, 25))
    frame_b = Image.new("RGB", (200, 300), (25, 25, 25))
    ImageDraw.Draw(frame_b).rectangle([50, 50, 150, 150], fill=(230, 230, 230))
    tpl_path = tmp_path / "box.png"
    frame_b.crop((45, 45, 155, 155)).save(tpl_path)

    adb = MockAdb(frames=[_png_bytes(frame_a), _png_bytes(frame_b), _png_bytes(frame_b)])
    driver = _make_driver(tmp_path, adb)

    # hold
    hres = driver.hold("100,150", duration_ms=1200)
    assert hres["duration_ms"] == 1200
    assert ["input", "swipe", "100", "150", "100", "150", "1200"] in adb.calls

    # wait --change with --crop
    wres = driver.wait_for(change=True, crop="40,40,120,120", threshold=5.0, interval=0.01, timeout=2.0)
    assert wres["matched"] is True

    # conflicting predicates
    with pytest.raises(ValidationError):
        driver.wait_for(change=True, stable_frame=True)

    # out-of-bounds crop fails immediately instead of spinning to timeout
    with pytest.raises(ValidationError):
        driver.wait_for(change=True, crop="500,500,50,50", interval=0.01, timeout=2.0)

    # find_image --tap
    fres = driver.find_image(tpl_path, threshold=0.9, tap=True)
    assert fres["found"] is True and fres["tapped"] is True
    cx, cy = fres["center"]
    assert ["input", "tap", str(cx), str(cy)] in adb.calls

    # capture_shot with --annotate + --grid
    driver.dump_hierarchy_xml = lambda timeout=10.0: (  # type: ignore[method-assign]
        "<hierarchy rotation='0'>"
        "<node class='android.widget.Button' text='Start' clickable='true' bounds='[20,30][180,90]'/>"
        "</hierarchy>"
    )
    ann_out = tmp_path / "annotated.png"
    shot_res = driver.capture_shot(ann_out, max_dim=0, annotate=True, grid=True, grid_step=100)
    assert ann_out.exists()
    assert shot_res.annotations is not None and len(shot_res.annotations) == 1
    assert shot_res.annotations[0]["ref"] == "1.1"
    assert shot_res.annotations[0]["bounds"] == [20, 30, 180, 90]


# --- Intents: share ---


def test_share_content_media_and_text(tmp_path: Path) -> None:
    clip = tmp_path / "demo.mp4"
    clip.write_bytes(b"0" * 128)

    def handler(args: list[str]) -> str | None:
        if args[:2] == ["content", "query"]:
            if not adb.pushed:
                return ""
            return (
                "Row: 0 _id=99, _data=/storage/emulated/0/DCIM/Phontrol/demo.mp4, _size=128, date_modified=1700000105\n"
            )
        if args[:2] == ["am", "start"]:
            return "Starting: Intent { act=android.intent.action.SEND }\n"
        return None

    adb = MockAdb(shell_handler=handler)
    res = share_content(
        adb,
        adb.serial,
        file_path=clip,
        text="hello #fyp",
        to_pkg="com.zhiliaoapp.musically",
    )
    assert res["shared"] is True
    assert res["media_uri"] == "content://media/external/video/media/99"
    assert res["mime"] == "video/mp4"
    am_cmds = [c[1] for c in adb.calls if c and c[0] == "shell_raw" and "android.intent.action.SEND" in c[1]]
    assert len(am_cmds) == 1
    am_cmd = am_cmds[0]
    assert "--eu" in am_cmd and "content://media/external/video/media/99" in am_cmd
    assert "--grant-read-uri-permission" in am_cmd
    assert "--es" in am_cmd and "hello #fyp" in am_cmd
    assert "-p" in am_cmd and "com.zhiliaoapp.musically" in am_cmd

    # Text-only share
    res2 = share_content(adb, adb.serial, text="just text", to_pkg="com.twitter.android")
    assert res2["mime"] == "text/plain"
    assert res2["media_uri"] is None

    with pytest.raises(ValidationError):
        share_content(adb, adb.serial)


# --- Popups ---


def test_popup_allow_deny_dismiss_and_forbidden_guard(tmp_path: Path) -> None:
    perm_elems = [
        Element(
            role="button",
            label="While using the app",
            bounds=Rect(50, 800, 620, 90),
            states=["clickable"],
            source="tree",
            resource_id="com.android.permissioncontroller:id/permission_allow_foreground_only_button",
        ),
        Element(
            role="button",
            label="Don't allow",
            bounds=Rect(50, 910, 620, 80),
            states=["clickable"],
            source="tree",
            resource_id="com.android.permissioncontroller:id/permission_deny_button",
        ),
    ]
    allow_pick = find_popup_action("com.android.permissioncontroller", perm_elems, policy="allow")
    assert allow_pick is not None and allow_pick[0].label == "While using the app"

    deny_pick = find_popup_action("com.android.permissioncontroller", perm_elems, policy="deny")
    assert deny_pick is not None and deny_pick[0].label == "Don't allow"

    dismiss_pick = find_popup_action("com.android.permissioncontroller", perm_elems, policy="dismiss")
    assert dismiss_pick is None

    # Destructive buttons must never match.
    danger_elems = [
        Element(
            role="button",
            label="Delete account",
            bounds=Rect(50, 800, 620, 90),
            states=["clickable"],
            source="tree",
            resource_id="id/delete",
        ),
        Element(
            role="button",
            label="Uninstall",
            bounds=Rect(50, 900, 620, 90),
            states=["clickable"],
            source="tree",
            resource_id="id/uninst",
        ),
    ]
    assert find_popup_action("com.example.app", danger_elems, policy="allow") is None

    # Multi-step dismiss with dry_run and live tap
    xml_dialog = (
        "<hierarchy rotation='0'>"
        "<node class='android.widget.Button' text='Not now' clickable='true' bounds='[100,900][600,980]'/>"
        "</hierarchy>"
    )
    xml_clean = (
        "<hierarchy rotation='0'><node class='android.widget.TextView' text='Home' bounds='[0,0][200,80]'/></hierarchy>"
    )
    calls = {"n": 0}

    adb = MockAdb()
    driver = _make_driver(tmp_path, adb)

    def dynamic_xml(timeout: float = 10.0) -> str:
        calls["n"] += 1
        return xml_dialog if calls["n"] <= 2 else xml_clean

    driver.dump_hierarchy_xml = dynamic_xml  # type: ignore[method-assign]
    dry = dismiss_popups(driver, policy="allow", dry_run=True, settle_sec=0)
    assert dry["dismissed_count"] == 1 and dry["actions"][0]["tapped"] is False

    live = dismiss_popups(driver, policy="allow", max_dialogs=3, settle_sec=0)
    assert live["dismissed_count"] == 1 and live["actions"][0]["tapped"] is True


# --- OTP ---


def test_otp_extraction_and_since_now() -> None:
    assert extract_otp_from_text("Your verification code is 482910. Expires in 5 minutes.") == ("482910", "482910")
    assert extract_otp_from_text("G-774120 is your Google verification code.") == ("774120", "G-774120")
    assert extract_otp_from_text("Login code: 314-926") == ("314926", "314-926")
    # Noise rejection
    assert extract_otp_from_text("Invoice total $1250 for 2026 subscription") is None
    assert extract_otp_from_text("Call us at +1 555-234-5678 at 14:30") is None

    items = [
        NotificationItem("com.google.android.apps.messaging", 0, 1, "TikTok", "Your TikTok code is 884210", ""),
        NotificationItem("com.other.app", 0, 2, "News", "Breaking 2026 story", ""),
    ]
    hit = extract_otp_from_items(items, sender_filter="tiktok")
    assert hit is not None and hit["code"] == "884210"

    # wait_for_otp with --since-now ignores baseline and catches new notification.
    old_dump = (
        "  NotificationRecord(0x1: pkg=com.sms user=UserHandle{0} id=1)\n"
        "    android.title=String (Auth)\n"
        "    android.text=String (Old code is 111111)\n"
    )
    new_dump = (
        old_dump + "  NotificationRecord(0x2: pkg=com.sms user=UserHandle{0} id=2)\n"
        "    android.title=String (Auth)\n"
        "    android.text=String (Your new code is 992841)\n"
    )
    poll = {"n": 0}

    def handler(args: list[str]) -> FakeProc | None:
        if args and args[0] == "shell" and "dumpsys notification" in args[1]:
            poll["n"] += 1
            return FakeProc(stdout=old_dump if poll["n"] <= 2 else new_dump)
        return None

    adb = MockAdb(shell_handler=handler)
    res = wait_for_otp(adb, adb.serial, since_now=True, timeout=2.0, interval=0.01)
    assert res["code"] == "992841" and res["since_now"] is True

    # Timeout when nothing new arrives.
    adb_static = MockAdb(shell_handler=lambda args: FakeProc(stdout=old_dump) if args and args[0] == "shell" else None)
    with pytest.raises(WaitTimeoutError):
        wait_for_otp(adb_static, adb_static.serial, since_now=True, timeout=0.05, interval=0.01)


# --- Conditions: net & battery ---


def test_net_and_battery_controls() -> None:
    def handler(args: list[str]) -> str | None:
        if args[:3] == ["settings", "get", "global"]:
            key = args[3]
            return {"airplane_mode_on": "0", "wifi_on": "1", "mobile_data": "1"}.get(key, "0")
        if args[:3] == ["ip", "-f", "inet"]:
            return "inet 192.168.1.42/24 brd 192.168.1.255 scope global wlan0\n"
        return None

    adb = MockAdb(shell_handler=handler)
    st = net_status(adb, adb.serial)
    assert st["wifi_enabled"] is True and st["wifi_ip"] == "192.168.1.42"

    res = net_set(adb, adb.serial, "offline")
    assert res["mode"] == "offline"
    assert ["svc", "wifi", "disable"] in adb.calls

    # Guard against killing Wi-Fi over TCP/IP ADB without --force
    with pytest.raises(ValidationError):
        net_set(adb, "192.168.1.42:5555", "wifi-off", force=False)
    res_forced = net_set(adb, "192.168.1.42:5555", "wifi-off", force=True)
    assert res_forced["mode"] == "wifi-off"

    # Battery
    bst = battery_status(adb, adb.serial)
    assert bst["level_pct"] == 82 and bst["status"] == "charging"
    bset = battery_set(adb, adb.serial, level=15, status="discharging", unplug=True)
    assert bset["mocked"] is True
    assert ["dumpsys", "battery", "unplug"] in adb.calls
    assert ["dumpsys", "battery", "set", "level", "15"] in adb.calls
    assert ["dumpsys", "battery", "set", "status", "3"] in adb.calls
    with pytest.raises(ValidationError):
        battery_set(adb, adb.serial, level=105)
    breset = battery_reset(adb, adb.serial)
    assert breset["reset"] is True and ["dumpsys", "battery", "reset"] in adb.calls


# --- QA Session ---


def test_qa_session_lifecycle_and_crash_bundle(tmp_path: Path) -> None:
    crash_log = (
        "12-11 23:00:01.000  4242  4242 E AndroidRuntime: FATAL EXCEPTION: main\n"
        "12-11 23:00:01.001  4242  4242 E AndroidRuntime: Process: com.example.app, PID: 4242\n"
        "12-11 23:00:01.002  4242  4242 E AndroidRuntime: java.lang.RuntimeException: boom\n"
    )

    def handler(args: list[str]) -> str | None:
        if args and args[0] == "logcat":
            return crash_log
        return None

    adb = MockAdb(shell_handler=handler)
    driver = _make_driver(tmp_path, adb)
    out_dir = tmp_path / "qa_run"

    started = session_start(driver, out_dir=out_dir, pkg="com.example.app", record=False)
    assert started["started"] is True
    assert (out_dir / "vitals_start.json").exists()
    assert session_status(driver)["active"] is True

    with pytest.raises(PhontrolError):
        session_start(driver, out_dir=out_dir, pkg="com.example.app")

    summary = session_stop(driver)
    assert summary["status"] == "crash_detected"
    assert summary["crash_lines"] == 3
    assert summary["gfxinfo"]["available"] is True
    assert summary["gfxinfo"]["total_frames"] == 120
    assert (out_dir / "summary.json").exists()
    assert (out_dir / "vitals.json").exists()
    assert (out_dir / "crashes.json").exists()
    assert (out_dir / "logs.txt").exists()
    assert (out_dir / "last_screen.txt").exists()
    assert (out_dir / "last_screen.png").exists()
    assert session_status(driver)["active"] is False


# --- Macro & Batch v0.3 actions ---


def test_macro_record_stop_and_replay(tmp_path: Path) -> None:
    adb = MockAdb()
    driver = _make_driver(tmp_path, adb)
    macro_file = tmp_path / "flow.json"

    macro_start(driver.store, macro_file)
    assert macro_status(driver.store)["active"] is True
    assert macro_record_step(driver.store, {"action": "hold", "target": "100,200", "ms": 800}) is True
    assert macro_record_step(driver.store, {"action": "battery", "level": 20, "unplug": True}) is True
    assert macro_record_step(driver.store, {"action": "battery", "reset": True}) is True

    saved = macro_stop(driver.store)
    assert saved["saved"] is True and saved["step_count"] == 3
    assert macro_file.exists()

    dry, code = macro_run(driver=None, path=macro_file, dry_run=True)
    assert code == 0 and dry["dry_run"] is True and dry["step_count"] == 3

    report, exit_code = macro_run(driver=driver, path=macro_file, dry_run=False)
    assert exit_code == 0 and report["executed"] == 3 and report["failed"] == 0

    # Empty macro rejected and journal cleaned
    macro_start(driver.store, tmp_path / "empty.json")
    with pytest.raises(ValidationError):
        macro_stop(driver.store)
    assert macro_status(driver.store)["active"] is False


def test_batch_v03_validation_and_dispatch(tmp_path: Path) -> None:
    steps = parse_batch_document(
        json.dumps(
            {
                "steps": [
                    {"action": "hold", "target": "50,60", "ms": 750},
                    {"action": "popup_dismiss", "policy": "allow", "max": 2, "dry_run": True},
                    {"action": "net", "mode": "online"},
                    {"action": "battery", "level": 50, "status": "discharging"},
                    {"action": "battery", "reset": True},
                ]
            }
        )
    )
    adb = MockAdb()
    driver = _make_driver(tmp_path, adb)
    report, code = execute_batch(driver, steps)
    assert code == 0 and report["executed"] == 5 and report["failed"] == 0

    # Reject bool for int and invalid enums statically
    with pytest.raises(ValidationError):
        parse_batch_document(json.dumps([{"action": "hold", "target": "50,60", "ms": True}]))
    with pytest.raises(ValidationError):
        parse_batch_document(json.dumps([{"action": "net", "mode": "bogus"}]))
    with pytest.raises(ValidationError):
        parse_batch_document(json.dumps([{"action": "wait", "change": True, "stable_frame": True}]))


def test_cli_help_and_macro_dry_run(tmp_path: Path) -> None:
    runner = CliRunner()
    res = runner.invoke(cli, ["--help"])
    assert res.exit_code == 0
    for cmd_name in ("hold", "share", "find-image", "popup", "otp", "net", "battery", "session", "macro"):
        assert cmd_name in res.output

    macro_file = tmp_path / "m.json"
    macro_file.write_text(json.dumps({"steps": [{"action": "key", "key": "home"}]}), encoding="utf-8")
    dry = runner.invoke(cli, ["--json", "macro", "run", str(macro_file), "--dry-run"])
    assert dry.exit_code == 0
    payload = json.loads(dry.output)
    assert payload["ok"] is True and payload["data"]["step_count"] == 1


def test_v03_codex_regressions(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    # 1. Recorded QA session uses time_limit / out_override / path correctly.
    adb = MockAdb()
    driver = _make_driver(tmp_path, adb)
    seen_rec: dict[str, Any] = {}

    def fake_rec_start(adb: Any, serial: str, store: Any, local_out: Path, **kwargs: Any) -> dict[str, Any]:
        seen_rec["start_kwargs"] = kwargs
        return {"status": "running", "local_out": str(local_out)}

    def fake_rec_status(adb: Any, serial: str, store: Any) -> dict[str, Any]:
        return {"status": "running"}

    def fake_rec_stop(
        adb: Any, serial: str, store: Any, out_override: Path | None = None, **kwargs: Any
    ) -> dict[str, Any]:
        seen_rec["stop_override"] = out_override
        assert out_override is not None
        out_override.write_bytes(b"fake-mp4")
        return {"path": str(out_override), "bytes": 8, "remote_cleaned": True, "status": "completed"}

    monkeypatch.setattr("phontrol.session.record_start", fake_rec_start)
    monkeypatch.setattr("phontrol.session.record_status", fake_rec_status)
    monkeypatch.setattr("phontrol.session.record_stop", fake_rec_stop)

    sdir = tmp_path / "rec_session"
    session_start(driver, out_dir=sdir, pkg="com.example.app", record=True, max_seconds=60)
    assert seen_rec["start_kwargs"]["time_limit"] == 60
    assert session_status(driver)["recording_active"] is True
    summary = session_stop(driver)
    assert seen_rec["stop_override"] == (sdir / "video.mp4").resolve()
    assert summary["artifacts"]["video"] == str((sdir / "video.mp4").resolve())

    # 2. share stderr error detection (Android 11 exits 0 with stderr error) + touch on overwrite.
    clip = tmp_path / "old.mp4"
    clip.write_bytes(b"1" * 64)

    def share_err_handler(args: list[str]) -> Any:
        if args[:2] == ["content", "query"]:
            if not adb_share.pushed:
                return ""
            return "Row: 0 _id=7, _data=/storage/emulated/0/DCIM/Phontrol/old.mp4, _size=64, date_modified=1700000105\n"
        return None

    adb_share = MockAdb(shell_handler=share_err_handler)
    orig_shell_raw = adb_share.shell_raw

    def shell_raw_err(serial: str, cmd: str, timeout: float = 15.0, check: bool = True) -> FakeProc:
        if "android.intent.action.SEND" in cmd:
            return FakeProc(stdout="", stderr="Error: Activity not started, unable to resolve Intent", returncode=0)
        return orig_shell_raw(serial, cmd, timeout=timeout, check=check)

    adb_share.shell_raw = shell_raw_err  # type: ignore[method-assign]
    with pytest.raises(PhontrolError) as exc_share:
        share_content(adb_share, adb_share.serial, file_path=clip, to_pkg="com.nonexistent.app")
    assert exc_share.value.code == "share_failed"
    assert any(c[:1] == ["touch"] for c in adb_share.calls)

    # 3. Wireless mDNS ADB serial guard.
    with pytest.raises(ValidationError) as exc_net:
        net_set(adb, "adb-SER123-xyz._adb-tls-connect._tcp", "offline", force=False)
    assert exc_net.value.code == "wifi_adb_guard"

    # 4. QA session detects crash buried behind >500 normal log lines, and marks incomplete if logs fail.
    flood_log = (
        "12-11 23:00:01.000  4242  4242 E AndroidRuntime: FATAL EXCEPTION: main\n"
        "12-11 23:00:01.001  4242  4242 E AndroidRuntime: Process: com.example.app, PID: 4242\n"
        "12-11 23:00:01.002  4242  4242 E AndroidRuntime: java.lang.IllegalStateException: buried\n"
        + "".join(f"12-11 23:00:02.{i:03d}  4242  4242 I AppTag  : normal line {i}\n" for i in range(550))
    )
    adb_flood = MockAdb(shell_handler=lambda a: flood_log if a and a[0] == "logcat" else None)
    drv_flood = _make_driver(tmp_path / "flood", adb_flood)
    session_start(drv_flood, out_dir=tmp_path / "flood_out", pkg="com.example.app", record=False)
    flood_sum = session_stop(drv_flood)
    assert flood_sum["status"] == "crash_detected"
    assert flood_sum["crash_lines"] == 3

    def fail_logs(a: list[str]) -> str | None:
        if a and a[0] == "logcat":
            raise PhontrolError("adb_failed", "logcat broken")
        return None

    adb_logerr = MockAdb(shell_handler=fail_logs)
    drv_logerr = _make_driver(tmp_path / "logerr", adb_logerr)
    session_start(drv_logerr, out_dir=tmp_path / "logerr_out", record=False)
    err_sum = session_stop(drv_logerr)
    assert err_sum["status"] == "incomplete"
    assert err_sum["logs_collected"] is False

    # 5. Batch find_image miss fails closed + share non-string mime rejected statically.
    with pytest.raises(ValidationError):
        parse_batch_document(json.dumps([{"action": "share", "text": "x", "mime": 42}]))
    scene = Image.new("RGB", (200, 200), (20, 20, 20))
    miss_tpl_img = Image.new("RGB", (32, 32), (240, 240, 240))
    ImageDraw.Draw(miss_tpl_img).line([(0, 0), (32, 32)], fill=(10, 10, 10), width=4)
    miss_tpl = tmp_path / "miss.png"
    miss_tpl_img.save(miss_tpl)
    adb_miss = MockAdb(frames=[_png_bytes(scene)])
    drv_miss = _make_driver(tmp_path / "miss", adb_miss)
    steps = parse_batch_document(
        json.dumps(
            [
                {"action": "find_image", "template": str(miss_tpl), "threshold": 0.9, "tap": True},
                {"action": "key", "key": "enter"},
            ]
        )
    )
    rep, code = execute_batch(drv_miss, steps)
    assert code != 0 and rep["failed"] == 1 and rep["executed"] == 1

    # 6. Popup dismissal ignores generic "Close" on a full non-modal screen (>8 elements).
    ordinary_screen = [
        Element(
            role="button", label="Close", bounds=Rect(10, 10, 80, 80), states=["clickable"], resource_id="id/top_close"
        )
    ] + [Element(role="text", label=f"Item {i}", bounds=Rect(10, 100 + i * 50, 300, 40)) for i in range(10)]
    assert (
        find_popup_action(
            "com.example.app", ordinary_screen, policy="allow", focus_window="com.example.app/.MainActivity"
        )
        is None
    )

    # 7. Macro stop refuses overwriting newly created destination and refuses silent truncation.
    m_out = tmp_path / "race.json"
    macro_start(driver.store, m_out, overwrite=False)
    macro_record_step(driver.store, {"action": "key", "key": "home"})
    m_out.write_text("existing", encoding="utf-8")
    with pytest.raises(ValidationError) as exc_m:
        macro_stop(driver.store)
    assert exc_m.value.code == "file_exists"
    assert macro_status(driver.store)["active"] is True
    macro_stop(driver.store, overwrite=True)

    m_cap = tmp_path / "cap.json"
    macro_start(driver.store, m_cap, overwrite=True)
    for _ in range(102):
        macro_record_step(driver.store, {"action": "key", "key": "home"})
    assert macro_status(driver.store)["dropped_steps"] == 2
    with pytest.raises(PhontrolError) as exc_cap:
        macro_stop(driver.store)
    assert exc_cap.value.code == "macro_truncated"
    res_trunc = macro_stop(driver.store, allow_truncated=True)
    assert res_trunc["step_count"] == 100 and res_trunc["dropped_steps"] == 2

    # 8. wait --change + --text takes baseline immediately before text appears.
    f0 = Image.new("RGB", (200, 200), (20, 20, 20))
    f1 = Image.new("RGB", (200, 200), (220, 220, 220))
    adb_wc = MockAdb(frames=[_png_bytes(f0), _png_bytes(f1), _png_bytes(f1)])
    drv_wc = _make_driver(tmp_path / "wc", adb_wc)
    wc_calls = {"n": 0}

    def wc_xml(timeout: float = 10.0) -> str:
        wc_calls["n"] += 1
        if wc_calls["n"] == 1:
            return "<hierarchy rotation='0'><node class='android.widget.TextView' text='Loading' bounds='[0,0][100,40]'/></hierarchy>"
        return "<hierarchy rotation='0'><node class='android.widget.TextView' text='Ready' bounds='[0,0][100,40]'/></hierarchy>"

    drv_wc.dump_hierarchy_xml = wc_xml  # type: ignore[method-assign]
    wc_res = drv_wc.wait_for(text="Ready", change=True, threshold=10.0, interval=0.01, timeout=2.0)
    assert wc_res["matched"] is True

    # 9. OTP extraction picks code over card-ending digits and supports 9-10 digits.
    assert extract_otp_from_text("Card ending 1234. Verification code 598621") == ("598621", "598621")
    assert extract_otp_from_text("Your security code is 1234567890", min_digits=4, max_digits=10) == (
        "1234567890",
        "1234567890",
    )
