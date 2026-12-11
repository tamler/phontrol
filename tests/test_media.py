from __future__ import annotations

import subprocess
from pathlib import Path

import pytest
from PIL import Image

from phontrol.errors import PhontrolError, ValidationError
from phontrol.media import (
    frame_mean_diff,
    has_valid_mp4_boxes,
    is_blank_image,
    record_start,
    record_status,
    record_stop,
)
from phontrol.state import DeviceStateStore


class FakeRecordAdb:
    def __init__(self) -> None:
        self.alive = False
        self.remote_exists = False
        self.pull_should_fail = False
        self.pull_bytes = (
            b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom"
            b"\x00\x00\x00\x10moov\x00\x00\x00\x08mvhd"
            b"\x00\x00\x00\x0cmdat\x01\x02\x03\x04"
        )
        self.rm_called = False
        self.shell_cmds: list[str] = []

    def run(
        self, args: list[str], serial: str | None = None, timeout: float = 30.0, check: bool = True
    ) -> subprocess.CompletedProcess[str]:
        cmd = " ".join(args)
        self.shell_cmds.append(cmd)
        if "screenrecord" in cmd:
            self.alive = True
            self.remote_exists = True
        return subprocess.CompletedProcess(["adb"], 0, "", "")

    def shell_raw(
        self, serial: str, cmd: str, timeout: float = 30.0, check: bool = False
    ) -> subprocess.CompletedProcess[str]:
        self.shell_cmds.append(cmd)
        if "kill -INT" in cmd:
            self.alive = False
            return subprocess.CompletedProcess(["adb"], 0, "", "")
        if "echo ALIVE" in cmd:
            return subprocess.CompletedProcess(["adb"], 0, "ALIVE\n" if self.alive else "DEAD\n", "")
        if "test -s" in cmd:
            return subprocess.CompletedProcess(["adb"], 0, "YES\n" if self.remote_exists else "NO\n", "")
        return subprocess.CompletedProcess(["adb"], 0, "", "")

    def shell_args(self, serial: str, args: list[str], timeout: float = 20.0, check: bool = True) -> str:
        if args[:1] == ["cat"] and args[1].endswith(".pid"):
            return "4321\n"
        if args[:2] == ["rm", "-f"] and not args[2].endswith(".pid"):
            self.rm_called = True
            self.remote_exists = False
        return ""

    def pull_file(self, serial: str, remote_path: str, local_path: Path, timeout: float = 60.0) -> None:
        if self.pull_should_fail:
            raise PhontrolError("adb_error", "USB disconnected during pull")
        local_path.write_bytes(self.pull_bytes)


def test_blank_and_frame_diff_helpers() -> None:
    black = Image.new("RGB", (64, 64), color=(0, 0, 0))
    white = Image.new("RGB", (64, 64), color=(255, 255, 255))
    assert is_blank_image(black) is True
    assert is_blank_image(white) is False
    assert frame_mean_diff(black, black) == 0.0
    assert frame_mean_diff(black, white) == 255.0


def test_mp4_box_validation(tmp_path: Path) -> None:
    bad = tmp_path / "bad.mp4"
    bad.write_bytes(b"not an mp4 file at all" * 5)
    assert has_valid_mp4_boxes(bad) is False

    # Plain text merely containing the substrings 'ftyp' and 'moov' must be rejected.
    spoof = tmp_path / "spoof.mp4"
    spoof.write_bytes(b"xxxxftypplain text with moov inside" * 4)
    assert has_valid_mp4_boxes(spoof) is False

    # Bare 8-byte ftyp + 8-byte moov headers (zero payloads) must be rejected.
    bare_headers = tmp_path / "bare.mp4"
    bare_headers.write_bytes(b"\x00\x00\x00\x08ftyp\x00\x00\x00\x08moov")
    assert has_valid_mp4_boxes(bare_headers) is False

    # 32-byte all-zero payloads for ftyp + moov (no brand, no mvhd/trak, no mdat) must be rejected.
    zero_payloads = tmp_path / "zero.mp4"
    zero_payloads.write_bytes(b"\x00\x00\x00\x10ftyp" + b"\x00" * 8 + b"\x00\x00\x00\x10moov" + b"\x00" * 8)
    assert has_valid_mp4_boxes(zero_payloads) is False

    # Valid ISO BMFF top-level boxes: ftyp (24B) + moov/mvhd (16B) + mdat (12B) = 52 bytes exact.
    good = tmp_path / "good.mp4"
    good.write_bytes(
        b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom"
        b"\x00\x00\x00\x10moov\x00\x00\x00\x08mvhd"
        b"\x00\x00\x00\x0cmdat\x01\x02\x03\x04"
    )
    assert has_valid_mp4_boxes(good) is True


def test_mediastore_row_parser_handles_commas_and_rejects_nulls() -> None:
    from phontrol.media import _parse_mediastore_row

    row = "Row: 0 _id=99, _data=/storage/emulated/0/DCIM/Phontrol/a,b.png, _size=1234, date_modified=1700000000"
    parsed = _parse_mediastore_row(row)
    assert parsed == ("99", "/storage/emulated/0/DCIM/Phontrol/a,b.png", 1234, 1700000000)

    tricky = "Row: 0 _id=99, _data=/sdcard/a, _size=7, date_modified=99.png, _size=1234, date_modified=1700000000"
    assert _parse_mediastore_row(tricky) == (
        "99",
        "/sdcard/a, _size=7, date_modified=99.png",
        1234,
        1700000000,
    )

    null_row = "Row: 0 _id=100, _data=/storage/emulated/0/DCIM/Phontrol/x.png, _size=NULL, date_modified=NULL"
    parsed_null = _parse_mediastore_row(null_row)
    assert parsed_null == ("100", "/storage/emulated/0/DCIM/Phontrol/x.png", None, None)


def test_record_committed_local_rejects_redirect_and_keeps_journal_on_rm_failure(tmp_path: Path) -> None:
    adb = FakeRecordAdb()
    store = DeviceStateStore(tmp_path / "state", "hw_rec2")
    saved = tmp_path / "saved.mp4"
    saved.write_bytes(
        b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom"
        b"\x00\x00\x00\x10moov\x00\x00\x00\x08mvhd"
        b"\x00\x00\x00\x0cmdat\x01\x02\x03\x04"
    )
    store.save_record(
        {
            "status": "committed_local",
            "remote_path": "/sdcard/Download/.phontrol-rec-xyz.mp4",
            "local_out": str(saved),
        }
    )

    with pytest.raises(ValidationError) as exc:
        record_stop(adb, "SER", store, out_override=tmp_path / "other.mp4")  # type: ignore[arg-type]
    assert exc.value.code == "record_already_committed"

    dir_store = DeviceStateStore(tmp_path / "state_dir", "hw_rec_dir")
    dir_store.save_record(
        {
            "status": "committed_local",
            "remote_path": "/sdcard/Download/.phontrol-rec-dir.mp4",
            "local_out": str(tmp_path),
        }
    )
    with pytest.raises(PhontrolError) as derr:
        record_stop(adb, "SER", dir_store)  # type: ignore[arg-type]
    assert derr.value.code == "record_missing_local"
    assert adb.rm_called is False

    missing_store = DeviceStateStore(tmp_path / "state_miss", "hw_rec_miss")
    missing_store.save_record(
        {
            "status": "committed_local",
            "remote_path": "/sdcard/Download/.phontrol-rec-miss.mp4",
            "local_out": str(tmp_path / "deleted.mp4"),
        }
    )
    with pytest.raises(PhontrolError) as merr:
        record_start(adb, "SER", missing_store, tmp_path / "next.mp4")  # type: ignore[arg-type]
    assert merr.value.code == "record_missing_local"
    assert adb.rm_called is False

    def fail_rm(serial: str, args: list[str], timeout: float = 20.0, check: bool = True) -> str:
        raise PhontrolError("adb_error", "device offline")

    adb.shell_args = fail_rm  # type: ignore[method-assign]
    res = record_stop(adb, "SER", store)  # type: ignore[arg-type]
    assert res["remote_cleaned"] is False
    assert store.load_record() is not None


def test_record_lifecycle_natural_exit_and_pull_before_delete(tmp_path: Path) -> None:
    adb = FakeRecordAdb()
    store = DeviceStateStore(tmp_path / "state", "hw_rec")
    out_mp4 = tmp_path / "clip.mp4"

    with pytest.raises(ValidationError):
        record_start(adb, "SER", store, out_mp4, time_limit=181)  # type: ignore[arg-type]

    started = record_start(adb, "SER", store, out_mp4, time_limit=10)  # type: ignore[arg-type]
    assert started["pid"] == 4321
    assert started["status"] == "running"

    # Simulate natural time-limit exit: process gone, remote file intact.
    adb.alive = False
    st = record_status(adb, "SER", store)  # type: ignore[arg-type]
    assert st["status"] == "exited_unpulled"

    # Failed pull MUST preserve remote file and journal for retry.
    adb.pull_should_fail = True
    with pytest.raises(PhontrolError):
        record_stop(adb, "SER", store)  # type: ignore[arg-type]
    assert adb.rm_called is False
    assert store.load_record() is not None
    assert not out_mp4.exists()

    # Retry succeeds: pulls, validates boxes, commits locally, THEN deletes remote file.
    adb.pull_should_fail = False
    stopped = record_stop(adb, "SER", store)  # type: ignore[arg-type]
    assert stopped["status"] == "completed"
    assert out_mp4.exists()
    assert adb.rm_called is True
    assert store.load_record() is None
