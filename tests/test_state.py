from __future__ import annotations

from pathlib import Path

from phontrol.state import DeviceStateStore


def test_epoch_bumps_on_reset_and_preserves_recorder(tmp_path: Path) -> None:
    store = DeviceStateStore(tmp_path, "hw_abc123")
    st = store.load_refs()
    assert st.epoch == 1
    store.save_record({"status": "running", "pid": 4242, "remote_path": "/sdcard/Download/a.mp4"})

    new_epoch = store.reset_refs()
    assert new_epoch == 2
    st2 = store.load_refs()
    assert st2.epoch == 2
    assert st2.ref_map == {}

    # Recorder journal MUST survive state reset.
    rec = store.load_record()
    assert rec is not None
    assert rec["pid"] == 4242


def test_corrupt_refs_json_recovers_and_bumps_epoch(tmp_path: Path) -> None:
    store = DeviceStateStore(tmp_path, "hw_corrupt")
    assert store.read_epoch() == 1
    store.refs_path.write_text("{not valid json", encoding="utf-8")

    recovered = store.load_refs()
    assert recovered.epoch == 2
    assert store.read_epoch() == 2
    assert recovered.ref_map == {}


def test_exclusive_lock_roundtrip(tmp_path: Path) -> None:
    store = DeviceStateStore(tmp_path, "hw_lock")
    with store.lock(timeout=2.0):
        assert store.lock_path.exists()
