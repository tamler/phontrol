from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest
from click.testing import CliRunner

from phontrol.adb import AdbEndpoint, ResolvedDevice
from phontrol.batch import execute_batch, parse_batch_document
from phontrol.cli import cli
from phontrol.doctor import run_doctor
from phontrol.driver import PhoneDriver
from phontrol.errors import PhontrolError, ValidationError
from phontrol.notifications import parse_notifications_dumpsys
from phontrol.ocr import OcrBox, parse_tesseract_tsv
from phontrol.skill import install_skill, load_bundled_skill
from phontrol.state import DeviceStateStore


def test_repo_and_bundled_skill_parity() -> None:
    repo_skill = Path(__file__).resolve().parents[1] / "SKILL.md"
    assert repo_skill.read_text(encoding="utf-8") == load_bundled_skill()


def test_skill_install_preflight_symlink_and_upgrade(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()

    # Fresh install into both directories works.
    res = install_skill(target="both", force=False, home=home)
    assert len(res["installed"]) == 2
    agents_file = home / ".agents" / "skills" / "phontrol" / "SKILL.md"
    claude_file = home / ".claude" / "skills" / "phontrol" / "SKILL.md"
    assert agents_file.exists() and claude_file.exists()

    # Re-installing over an existing phontrol-owned skill succeeds without --force.
    install_skill(target="both", force=False, home=home)

    # Conflict on second destination must fail preflight WITHOUT modifying first destination.
    agents_file.write_text("---\nname: phontrol\n---\nold\n", encoding="utf-8")
    claude_file.write_text("unrelated user file mentioning name: phontrol in prose\n", encoding="utf-8")
    with pytest.raises(PhontrolError) as exc:
        install_skill(target="both", force=False, home=home)
    assert exc.value.code == "file_exists"
    assert agents_file.read_text(encoding="utf-8") == "---\nname: phontrol\n---\nold\n"

    # Symlink parent must be rejected without --force.
    outside = tmp_path / "outside"
    outside.mkdir()
    sym_home = tmp_path / "symhome"
    (sym_home / ".agents" / "skills").mkdir(parents=True)
    (sym_home / ".agents" / "skills" / "phontrol").symlink_to(outside)
    with pytest.raises(PhontrolError) as sexc:
        install_skill(target="agents", force=False, home=sym_home)
    assert sexc.value.code == "symlink_conflict"


def test_parse_tesseract_tsv_groups_lines_and_normalizes_confidence() -> None:
    tsv = "\n".join(
        [
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext",
            "1\t1\t0\t0\t0\t0\t0\t0\t600\t300\t-1\t",
            "5\t1\t1\t1\t1\t1\t100\t120\t80\t30\t90\tPLAY",
            "5\t1\t1\t1\t1\t2\t190\t120\t90\t30\t80\tGAME",
            "5\t1\t2\t1\t1\t1\t100\t200\t120\t28\t95\tSETTINGS",
            "5\t1\t2\t1\t1\t2\t220\t200\t10\t28\t-1\t",
        ]
    )
    boxes = parse_tesseract_tsv(tsv)
    assert len(boxes) == 2
    assert boxes[0].text == "PLAY GAME"
    assert (boxes[0].x, boxes[0].y, boxes[0].w, boxes[0].h) == (100, 120, 180, 30)
    assert abs(boxes[0].confidence - 0.85) < 1e-6
    assert boxes[1].text == "SETTINGS"
    assert abs(boxes[1].confidence - 0.95) < 1e-6


def test_parse_notifications_active_only_and_filter() -> None:
    raw = """
    Current Notification Manager state:
      Notification List:
        NotificationRecord(0x1: pkg=com.tiktok.app user=UserHandle{0} id=10 tag=null importance=3)
          android.title=String (Video uploaded)
          android.text=String (Your post is live!)
        NotificationRecord(0x2: pkg=android user=UserHandle{-1} id=26 tag=null importance=4)
          android.title=String (USB debugging connected)
          android.text=String (Tap to turn off)
      Historical Notifications:
        NotificationRecord(0x3: pkg=com.tiktok.app user=UserHandle{0} id=99 tag=null importance=3)
          android.title=String (Old historical alert)
          android.text=String (Should not appear)
    """
    items, truncated = parse_notifications_dumpsys(raw, max_items=10)
    assert truncated is False
    assert len(items) == 2
    assert items[0].package == "com.tiktok.app"
    assert items[0].title == "Video uploaded"
    assert not any("Old historical" in i.title for i in items)

    filtered, _ = parse_notifications_dumpsys(raw, pkg_filter="com.tiktok.app", max_items=10)
    assert len(filtered) == 1
    assert filtered[0].text == "Your post is live!"

    with pytest.raises(PhontrolError) as exc:
        parse_notifications_dumpsys("Permission Denial: can't dump notification")
    assert exc.value.code == "notifications_unavailable"


class _FakeDriverAdb:
    def __init__(self) -> None:
        self.shell_calls: list[list[str]] = []
        self.meta: dict[str, object] = {
            "width": 720,
            "height": 1560,
            "physical_width": 720,
            "physical_height": 1560,
            "rotation": 0,
            "app_pkg": "com.demo.app",
            "focus_window": "com.demo.app/.Main",
            "awake": True,
            "locked": False,
        }
        self.settings: dict[str, str] = {"accelerometer_rotation": "1", "user_rotation": "0"}
        self.night_mode = "no"

    def screen_meta(self, serial: str, timeout: float = 8.0) -> dict[str, object]:
        return dict(self.meta)

    def shell_args(self, serial: str, args: list[str], timeout: float = 20.0, check: bool = True) -> str:
        self.shell_calls.append(list(args))
        if args[:2] == ["am", "get-current-user"]:
            return "0\n"
        if args[:4] == ["settings", "--user", "0", "get"]:
            return self.settings.get(args[-1], "0") + "\n"
        if args[:4] == ["settings", "--user", "0", "put"]:
            self.settings[args[-2]] = args[-1]
            return ""
        if args[:3] == ["cmd", "uimode", "night"]:
            if len(args) == 4:
                self.night_mode = args[3]
            return f"Night mode: {self.night_mode}\n"
        return ""

    def run(
        self, args: list[str], serial: str | None = None, timeout: float = 30.0, check: bool = True
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(["adb"], 0, "", "")


def _make_v02_driver(tmp_path: Path, xml: str) -> tuple[_FakeDriverAdb, PhoneDriver]:
    adb = _FakeDriverAdb()
    dev = ResolvedDevice("SER1", "hw_v02", "SER1", True, AdbEndpoint("127.0.0.1", 5037))
    store = DeviceStateStore(tmp_path, dev.device_key)
    driver = PhoneDriver(adb=adb, device=dev, store=store)  # type: ignore[arg-type]
    driver.dump_hierarchy_xml = lambda timeout=10.0: xml  # type: ignore[method-assign]
    return adb, driver


def test_tap_text_deduplicates_ocr_and_fails_closed_on_ambiguity(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import io

    from PIL import Image

    xml = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.Button" text="Post" clickable="true" bounds="[100,200][300,280]" />
      <node package="com.demo.app" class="android.widget.Button" text="Post" enabled="false" clickable="true" bounds="[100,400][300,480]" />
    </hierarchy>
    """
    adb, driver = _make_v02_driver(tmp_path, xml)
    buf = io.BytesIO()
    Image.new("RGB", (720, 1560), color=(20, 20, 20)).save(buf, format="PNG")
    monkeypatch.setattr(
        "phontrol.driver.capture_pil_image",
        lambda _a, _s, timeout=10.0: (Image.new("RGB", (720, 1560)), buf.getvalue()),
    )
    # OCR sees BOTH the enabled Post button (duplicate!) and the disabled Post button (must ignore!).
    monkeypatch.setattr(
        "phontrol.driver.run_ocr",
        lambda _p, timeout=12.0: [
            OcrBox("Post", 120, 210, 100, 40, 0.95),
            OcrBox("Post", 120, 410, 100, 40, 0.95),
        ],
    )
    res = driver.tap_text("Post", ocr_mode="on")
    assert res["source"] == "tree"
    assert (res["x"], res["y"]) == (200, 240)
    assert ["input", "tap", "200", "240"] in adb.shell_calls

    # Two enabled matches without --index -> ambiguous_match with ZERO input sent.
    xml_dup = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.Button" text="Open" clickable="true" bounds="[10,10][100,50]" />
      <node package="com.demo.app" class="android.widget.Button" text="Open" clickable="true" bounds="[10,100][100,140]" />
    </hierarchy>
    """
    adb2, driver2 = _make_v02_driver(tmp_path / "d2", xml_dup)
    with pytest.raises(ValidationError) as exc:
        driver2.tap_text("Open")
    assert exc.value.code == "ambiguous_match"
    assert not any(c and c[0] == "input" for c in adb2.shell_calls)

    # Explicit --index 1 taps second match cleanly.
    res2 = driver2.tap_text("Open", index=1)
    assert (res2["x"], res2["y"]) == (55, 120)


def test_read_list_overlap_dedup_and_stops_before_swipe_on_app_change(tmp_path: Path) -> None:
    pages = [
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="androidx.recyclerview.widget.RecyclerView" scrollable="true" bounds="[0,100][720,1400]">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row A" bounds="[10,120][700,200]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row B" bounds="[10,220][700,300]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row C" bounds="[10,320][700,400]" />'
        "</node></hierarchy>",
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="androidx.recyclerview.widget.RecyclerView" scrollable="true" bounds="[0,100][720,1400]">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row B" bounds="[10,120][700,200]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row C" bounds="[10,220][700,300]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row D" bounds="[10,320][700,400]" />'
        "</node></hierarchy>",
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="androidx.recyclerview.widget.RecyclerView" scrollable="true" bounds="[0,100][720,1400]">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row B" bounds="[10,120][700,200]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row C" bounds="[10,220][700,300]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row D" bounds="[10,320][700,400]" />'
        "</node></hierarchy>",
    ]
    idx = {"i": 0}
    adb, driver = _make_v02_driver(tmp_path, pages[0])

    def next_xml(timeout: float = 10.0) -> str:
        val = pages[min(idx["i"], len(pages) - 1)]
        idx["i"] += 1
        return val

    driver.dump_hierarchy_xml = next_xml  # type: ignore[method-assign]
    res = driver.read_list(max_screens=5, settle_ms=0)
    assert res["items"] == ["Row A", "Row B", "Row C", "Row D"]
    assert res["stopped_reason"] == "no_progress"

    # App change detected BEFORE swipe must result in ZERO swipes.
    adb2, driver2 = _make_v02_driver(tmp_path / "r2", pages[0])
    calls = {"n": 0}

    def switching_meta(serial: str, timeout: float = 8.0) -> dict[str, object]:
        calls["n"] += 1
        m = dict(adb2.meta)
        if calls["n"] >= 3:
            m["app_pkg"] = "com.other.app"
        return m

    adb2.screen_meta = switching_meta  # type: ignore[method-assign]
    res2 = driver2.read_list(max_screens=3, settle_ms=0)
    assert res2["stopped_reason"] == "app_changed"
    assert not any(c[:2] == ["input", "swipe"] for c in adb2.shell_calls)


def test_batch_static_validation_and_execution(tmp_path: Path) -> None:
    # Trailing invalid step MUST be rejected upfront before running step 0.
    bad_json = json.dumps(
        [{"action": "key", "key": "home"}, {"action": "swipe", "start": "1,2", "end": "3,4", "ms": 1}]
    )
    with pytest.raises(ValidationError):
        parse_batch_document(bad_json)

    # Sleep budget cap (>60s aggregate) rejected upfront.
    too_sleepy = json.dumps(
        [{"action": "sleep", "seconds": 25}, {"action": "sleep", "seconds": 25}, {"action": "sleep", "seconds": 20}]
    )
    with pytest.raises(ValidationError) as sexc:
        parse_batch_document(too_sleepy)
    assert sexc.value.code == "batch_sleep_limit"

    adb, driver = _make_v02_driver(tmp_path, '<hierarchy rotation="0" />')
    steps = parse_batch_document(json.dumps([{"action": "key", "key": "home"}, {"action": "sleep", "seconds": 0}]))
    report, rc = execute_batch(driver, steps)
    assert rc == 0
    assert report["executed"] == 2 and report["failed"] == 0
    assert ["input", "keyevent", "KEYCODE_HOME"] in adb.shell_calls


def test_rotate_theme_and_clipboard(tmp_path: Path) -> None:
    adb, driver = _make_v02_driver(tmp_path, '<hierarchy rotation="0" />')
    rot = driver.rotate("landscape")
    assert rot["current"] == {"accelerometer_rotation": "0", "user_rotation": "1"}
    # Ensure user_rotation was written BEFORE disabling accelerometer_rotation.
    puts = [c for c in adb.shell_calls if c[:4] == ["settings", "--user", "0", "put"]]
    assert puts[0][-2:] == ["user_rotation", "1"]
    assert puts[1][-2:] == ["accelerometer_rotation", "0"]

    th = driver.set_theme("dark")
    assert th["theme"] == "dark" and th["night_mode"] == "yes"

    class FakeU2:
        def __init__(self) -> None:
            self.clipboard: str | None = ""

        def set_clipboard(self, text: str) -> None:
            self.clipboard = text

    fake_u2 = FakeU2()
    driver._u2_device = fake_u2
    # Empty string is valid (distinct from None -> unavailable).
    assert driver.clipboard_get() == {"text": "", "chars": 0}
    driver.clipboard_set("hello clip")
    assert driver.clipboard_get() == {"text": "hello clip", "chars": 10}
    fake_u2.clipboard = None
    with pytest.raises(PhontrolError) as cexc:
        driver.clipboard_get()
    assert cexc.value.code == "clipboard_unavailable"


def test_doctor_and_cli_skill_print(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("phontrol.doctor.shutil.which", lambda name: None)
    doc = run_doctor()
    assert doc["healthy"] is False
    adb_check = next(c for c in doc["checks"] if c["name"] == "adb")
    assert adb_check["status"] == "fail"

    runner = CliRunner()
    res = runner.invoke(cli, ["--json", "skill", "print"])
    assert res.exit_code == 0
    payload = json.loads(res.output)
    assert payload["ok"] is True
    assert "name: phontrol" in payload["data"]["content"]


def test_v02_review_regressions(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    # 1. Batch rejects non-int scroll.ms upfront.
    bad_scroll = json.dumps([{"action": "key", "key": "home"}, {"action": "scroll", "direction": "down", "ms": "bad"}])
    with pytest.raises(ValidationError):
        parse_batch_document(bad_scroll)

    # 2. Notifications stops before Enqueued Notification List.
    enq_raw = """
    Notification List:
      NotificationRecord(0x1: pkg=com.a.app user=UserHandle{0} id=1 tag=null importance=3)
        android.title=String (Active)
    Enqueued Notification List:
      NotificationRecord(0x2: pkg=com.a.app user=UserHandle{0} id=2 tag=null importance=3)
        android.title=String (Pending)
    """
    items, _ = parse_notifications_dumpsys(enq_raw)
    assert [i.title for i in items] == ["Active"]

    # 3. read-list scrolling UP deduplicates prefix/suffix and ignores fixed headers outside list container.
    up_pages = [
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Fixed Header" bounds="[0,0][720,80]" />'
        '<node package="com.demo.app" class="androidx.recyclerview.widget.RecyclerView" scrollable="true" bounds="[0,100][720,1400]">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row B" bounds="[10,120][700,200]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row C" bounds="[10,220][700,300]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row D" bounds="[10,320][700,400]" />'
        "</node></hierarchy>",
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Fixed Header" bounds="[0,0][720,80]" />'
        '<node package="com.demo.app" class="androidx.recyclerview.widget.RecyclerView" scrollable="true" bounds="[0,100][720,1400]">'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row A" bounds="[10,120][700,200]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row B" bounds="[10,220][700,300]" />'
        '<node package="com.demo.app" class="android.widget.TextView" text="Row C" bounds="[10,320][700,400]" />'
        "</node></hierarchy>",
    ]
    idx = {"i": 0}
    _, driver = _make_v02_driver(tmp_path / "up", up_pages[0])
    driver.dump_hierarchy_xml = lambda timeout=10.0: up_pages[
        min(idx.__setitem__("i", idx["i"] + 1) or idx["i"] - 1, 1)
    ]  # type: ignore[method-assign]
    up_res = driver.read_list(direction="up", max_screens=2, settle_ms=0)
    assert up_res["items"] == ["Row A", "Row B", "Row C", "Row D"]

    # 4. doctor handles adb version timeout cleanly without uncaught TimeoutExpired.
    monkeypatch.setattr("phontrol.doctor.shutil.which", lambda name: "/usr/bin/adb" if name == "adb" else None)

    def raise_timeout(*args: object, **kwargs: object) -> None:
        raise subprocess.TimeoutExpired(cmd="adb", timeout=5.0)

    monkeypatch.setattr("phontrol.doctor.subprocess.run", raise_timeout)
    doc = run_doctor()
    assert doc["healthy"] is False
    adb_chk = next(c for c in doc["checks"] if c["name"] == "adb")
    assert adb_chk["status"] == "fail"

    # 5. Batch rejects string booleans, non-finite floats, and huge integer overflow upfront.
    with pytest.raises(ValidationError):
        parse_batch_document(json.dumps([{"action": "tap", "target": "10,20", "double": "false"}]))
    with pytest.raises(ValidationError):
        parse_batch_document('[{"action": "wait", "settle": true, "timeout": 1e309}]')
    with pytest.raises(ValidationError):
        parse_batch_document(f'[{{"action": "scroll", "direction": "down", "distance": {"9" * 401}}}]')

    # 6. Skill ownership rejects unclosed frontmatter and indented name: phontrol under another name.
    h2 = tmp_path / "h2"
    target_skill = h2 / ".agents" / "skills" / "phontrol" / "SKILL.md"
    target_skill.parent.mkdir(parents=True)
    target_skill.write_text("---\nname: other\ndescription: |\n  name: phontrol\n---\n", encoding="utf-8")
    with pytest.raises(PhontrolError) as oexc:
        install_skill(target="agents", force=False, home=h2)
    assert oexc.value.code == "file_exists"

    # 7. Upward read_list enforces max_items strictly (never overflows when room == 0).
    idx2 = {"i": 0}
    _, driver3 = _make_v02_driver(tmp_path / "upcap", up_pages[0])
    driver3.dump_hierarchy_xml = lambda timeout=10.0: up_pages[
        min(idx2.__setitem__("i", idx2["i"] + 1) or idx2["i"] - 1, 1)
    ]  # type: ignore[method-assign]
    capped = driver3.read_list(direction="up", max_screens=2, max_items=2, settle_ms=0)
    assert len(capped["items"]) == 2
    assert capped["truncated"] is True
