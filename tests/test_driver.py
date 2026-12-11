from __future__ import annotations

from pathlib import Path

import pytest

from phontrol.adb import AdbEndpoint, ResolvedDevice
from phontrol.driver import U2_IME_ID, PhoneDriver, parse_target
from phontrol.errors import PhontrolError, StaleRefError, ValidationError, WaitTimeoutError
from phontrol.state import DeviceStateStore


class FakeAdb:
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
        self.current_ime = "com.android.inputmethod.latin/.LatinIME"
        self.ime_installed = True
        self.broadcast_output = 'Broadcast completed: result=-1, data="success"'
        self.broadcast_raises = False

    def screen_meta(self, serial: str, timeout: float = 8.0) -> dict[str, object]:
        return dict(self.meta)

    def shell_args(self, serial: str, args: list[str], timeout: float = 20.0, check: bool = True) -> str:
        self.shell_calls.append(list(args))
        if args[:2] == ["am", "get-current-user"]:
            return "0\n"
        if args[:4] == ["ime", "list", "-a", "-s"]:
            return (f"{U2_IME_ID}\n" if self.ime_installed else "") + self.current_ime + "\n"
        if args[:4] == ["settings", "--user", "0", "get"]:
            return self.current_ime + "\n"
        if args[:4] == ["settings", "--user", "0", "put"]:
            self.current_ime = args[-1]
            return ""
        if args[:2] == ["am", "broadcast"]:
            if self.broadcast_raises:
                raise PhontrolError("adb_timeout", "timed out")
            return self.broadcast_output
        return ""


def _make_driver(tmp_path: Path, xml: str) -> tuple[FakeAdb, DeviceStateStore, PhoneDriver]:
    adb = FakeAdb()
    dev = ResolvedDevice("SER1", "hw_1111222233334444", "SER1", True, AdbEndpoint("127.0.0.1", 5037))
    store = DeviceStateStore(tmp_path, dev.device_key)
    driver = PhoneDriver(adb=adb, device=dev, store=store)  # type: ignore[arg-type]
    driver.dump_hierarchy_xml = lambda timeout=10.0: xml  # type: ignore[method-assign]
    return adb, store, driver


def test_stale_ref_blocks_input_on_app_change_or_missing_element(tmp_path: Path) -> None:
    xml_page1 = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.Button" text="Continue" clickable="true" bounds="[100,200][300,300]" />
    </hierarchy>
    """
    adb, _, driver = _make_driver(tmp_path, xml_page1)
    res = driver.capture_screen()
    ref = res["elements"][0]["ref"]
    assert ref == "1.1"

    # App changes before tap -> must raise StaleRefError and send ZERO `input` calls.
    adb.meta["app_pkg"] = "com.other.app"
    adb.meta["focus_window"] = "com.other.app/.Other"
    adb.shell_calls.clear()
    with pytest.raises(StaleRefError):
        driver.tap(ref, verify=True)
    assert not any(c and c[0] == "input" for c in adb.shell_calls)

    # Same app, but element disappears -> zero `input` calls.
    adb.meta["app_pkg"] = "com.demo.app"
    adb.meta["focus_window"] = "com.demo.app/.Main"
    driver.dump_hierarchy_xml = lambda timeout=10.0: (  # type: ignore[method-assign]
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="android.widget.Button" text="Cancel" clickable="true" bounds="[100,200][300,300]" />'
        "</hierarchy>"
    )
    adb.shell_calls.clear()
    with pytest.raises(StaleRefError):
        driver.tap(ref, verify=True)
    assert not any(c and c[0] == "input" for c in adb.shell_calls)


def test_type_text_uses_direct_adb_keyboard_and_restores_ime(tmp_path: Path) -> None:
    xml = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.EditText" text="" focused="true" bounds="[50,100][650,180]" />
    </hierarchy>
    """
    adb, store, driver = _make_driver(tmp_path, xml)
    res = driver.type_text("hello #fyp 🔥", clear=True, enter=True)
    assert res["method"] == "adb_keyboard_b64"
    # Original IME restored and backup cleared
    assert adb.current_ime == "com.android.inputmethod.latin/.LatinIME"
    assert store.load_ime() is None
    # Verify broadcast used ADB_KEYBOARD_INPUT_TEXT and NO clipboard calls occurred
    actions = [c for c in adb.shell_calls if c[:2] == ["am", "broadcast"]]
    assert any("ADB_KEYBOARD_CLEAR_TEXT" in a for a in actions)
    assert any("ADB_KEYBOARD_INPUT_TEXT" in a for a in actions)
    assert not any("clipboard" in " ".join(c).lower() for c in adb.shell_calls)
    assert ["input", "keyevent", "KEYCODE_ENTER"] in adb.shell_calls


def test_type_text_timeout_raises_input_uncertain_without_retry(tmp_path: Path) -> None:
    adb, _, driver = _make_driver(tmp_path, '<hierarchy rotation="0" />')
    adb.broadcast_raises = True
    with pytest.raises(PhontrolError) as exc:
        driver.type_text("hello", allow_ascii_fallback=True)
    assert exc.value.code == "input_uncertain"
    # Must NEVER fall back to `input text` after broadcast dispatch failed/timed out!
    assert not any(c[:2] == ["input", "text"] for c in adb.shell_calls)
    broadcasts = [c for c in adb.shell_calls if c[:2] == ["am", "broadcast"]]
    assert len(broadcasts) == 1


def test_restore_ime_does_not_clobber_manual_user_ime_switch(tmp_path: Path) -> None:
    adb, store, driver = _make_driver(tmp_path, '<hierarchy rotation="0" />')
    store.save_ime({"user": "0", "previous_ime": "com.old/.IME", "active_ime": U2_IME_ID})
    adb.current_ime = "com.gboard/.GboardIME"
    res = driver.restore_ime()
    assert res["restored"] is False
    assert res["reason"] == "user_changed_ime"
    assert adb.current_ime == "com.gboard/.GboardIME"
    assert store.load_ime() is None


def test_wait_empty_tree_never_satisfies_gone_or_settle(tmp_path: Path) -> None:
    _, _, driver = _make_driver(tmp_path, '<hierarchy rotation="0" />')
    with pytest.raises(WaitTimeoutError) as exc:
        driver.wait_for(gone="Loading", interval=0.05, timeout=0.25)
    assert exc.value.last_state.get("last_error") == "empty_ui_tree"


def test_parse_target_variants() -> None:
    assert parse_target("1.12") == ("ref", "1.12")
    assert parse_target("360,780") == ("coord", (360, 780))
    with pytest.raises(ValidationError):
        parse_target("12")


def test_duplicate_sibling_removal_and_uncertain_capture_fail_closed(tmp_path: Path) -> None:
    xml_two = """
    <hierarchy rotation="0">
      <node package="com.demo.app" class="android.widget.Button" text="Open" clickable="true" bounds="[10,10][100,40]" />
      <node package="com.demo.app" class="android.widget.Button" text="Open" clickable="true" bounds="[160,10][250,40]" />
    </hierarchy>
    """
    adb, _, driver = _make_driver(tmp_path, xml_two)
    res = driver.capture_screen()
    ref1 = res["elements"][0]["ref"]
    assert ref1 == "1.1"

    # First "Open" removed -> surviving second "Open" must NOT be tapped as 1.1!
    driver.dump_hierarchy_xml = lambda timeout=10.0: (  # type: ignore[method-assign]
        '<hierarchy rotation="0">'
        '<node package="com.demo.app" class="android.widget.Button" text="Open" clickable="true" bounds="[160,10][250,40]" />'
        "</hierarchy>"
    )
    adb.shell_calls.clear()
    with pytest.raises(StaleRefError):
        driver.tap(ref1, verify=True)
    assert not any(c and c[0] == "input" for c in adb.shell_calls)

    # Also test 1 -> 2 sibling insertion (inserting identical button before single "Open").
    res_single = driver.capture_screen()
    single_ref = res_single["elements"][0]["ref"]
    driver.dump_hierarchy_xml = lambda timeout=10.0: xml_two  # type: ignore[method-assign]
    adb.shell_calls.clear()
    with pytest.raises(StaleRefError):
        driver.tap(single_ref, verify=True)
    assert not any(c and c[0] == "input" for c in adb.shell_calls)

    # Mid-capture uncertainty (screen_meta changes between before and after) must also fail closed.
    driver.dump_hierarchy_xml = lambda timeout=10.0: xml_two  # type: ignore[method-assign]
    calls = {"n": 0}

    def flaky_meta(serial: str, timeout: float = 8.0) -> dict[str, object]:
        calls["n"] += 1
        m = dict(adb.meta)
        m["rotation"] = 0 if calls["n"] % 2 == 1 else 1
        return m

    adb.screen_meta = flaky_meta  # type: ignore[method-assign]
    adb.shell_calls.clear()
    with pytest.raises(StaleRefError):
        driver.tap(ref1, verify=True)
    assert not any(c and c[0] == "input" for c in adb.shell_calls)


def test_ime_backup_saved_before_u2_provisioning_and_restored_on_failure(tmp_path: Path) -> None:
    adb, store, driver = _make_driver(tmp_path, '<hierarchy rotation="0" />')
    adb.ime_installed = False

    def mutating_fail(user: str) -> bool:
        adb.current_ime = U2_IME_ID
        return False

    driver._ensure_u2_ime_installed = mutating_fail  # type: ignore[method-assign]
    with pytest.raises(PhontrolError) as exc:
        driver.type_text("hello 🔥")
    assert exc.value.code == "ime_unavailable"
    # Pre-mutation backup allowed immediate restore back to original IME!
    assert adb.current_ime == "com.android.inputmethod.latin/.LatinIME"
    assert store.load_ime() is None


def test_wait_runs_ocr_even_on_empty_game_tree_and_enforces_deadline(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import io
    import time as time_mod

    from PIL import Image

    from phontrol.ocr import OcrBox

    adb, _, driver = _make_driver(tmp_path, '<hierarchy rotation="0" />')
    buf = io.BytesIO()
    Image.new("RGB", (100, 100), color=(30, 30, 30)).save(buf, format="PNG")
    png_bytes = buf.getvalue()

    monkeypatch.setattr(
        "phontrol.driver.capture_pil_image",
        lambda _adb, _ser, timeout=8.0: (Image.new("RGB", (100, 100), color=(30, 30, 30)), png_bytes),
    )
    monkeypatch.setattr(
        "phontrol.driver.run_ocr",
        lambda _path, timeout=8.0: [OcrBox("PLAY GAME", 10, 10, 50, 20, 0.9)],
    )

    res = driver.wait_for(text="PLAY GAME", use_ocr=True, timeout=2.0)
    assert res["matched"] is True

    # Slow poll exceeding deadline must raise WaitTimeoutError instead of returning matched=True.
    def slow_meta(serial: str, timeout: float = 8.0) -> dict[str, object]:
        time_mod.sleep(0.15)
        return dict(adb.meta)

    adb.screen_meta = slow_meta  # type: ignore[method-assign]
    with pytest.raises(WaitTimeoutError):
        driver.wait_for(pkg="com.demo.app", timeout=0.05)


def test_restore_ime_from_null_fails_on_blank_verify_read(tmp_path: Path) -> None:
    adb, store, driver = _make_driver(tmp_path, '<hierarchy rotation="0" />')
    store.save_ime({"user": "0", "previous_ime": "null", "active_ime": U2_IME_ID})
    adb.current_ime = U2_IME_ID

    orig_shell = adb.shell_args

    def blank_after_delete(serial: str, args: list[str], timeout: float = 20.0, check: bool = True) -> str:
        if args[:4] == ["settings", "--user", "0", "delete"]:
            adb.current_ime = ""
            return ""
        return orig_shell(serial, args, timeout=timeout, check=check)

    adb.shell_args = blank_after_delete  # type: ignore[method-assign]
    with pytest.raises(PhontrolError) as exc:
        driver.restore_ime()
    assert exc.value.code == "ime_restore_failed"
    assert store.load_ime() is not None
