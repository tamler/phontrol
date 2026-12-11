from __future__ import annotations

import pytest

from phontrol.adb import (
    compute_device_key,
    quote_shell_args,
    resolve_adb_endpoint,
    validate_device_path,
    validate_package_name,
    validate_uri,
)
from phontrol.errors import ValidationError


def test_resolve_adb_endpoint_defaults_and_tcp_socket() -> None:
    ep = resolve_adb_endpoint({})
    assert ep.host == "127.0.0.1"
    assert ep.port == 5037

    ep2 = resolve_adb_endpoint({"ADB_SERVER_SOCKET": "tcp:127.0.0.1:5039"})
    assert ep2.host == "127.0.0.1"
    assert ep2.port == 5039


def test_resolve_adb_endpoint_rejects_non_tcp_socket() -> None:
    with pytest.raises(ValidationError) as exc:
        resolve_adb_endpoint({"ADB_SERVER_SOCKET": "localfilesystem:/tmp/adb.sock"})
    assert exc.value.code == "unsupported_adb_socket"


def test_quote_shell_args_neutralizes_metacharacters() -> None:
    cmd = quote_shell_args(
        [
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            "https://example.com/?a=1&b=$(id);rm -rf /",
        ]
    )
    assert "$(id)" in cmd
    # Entire dangerous URI must be single-quoted so /system/bin/sh cannot execute it.
    assert "'https://example.com/?a=1&b=$(id);rm -rf /'" in cmd

    with pytest.raises(ValidationError):
        quote_shell_args(["echo", "bad\x00arg"])


def test_validators_reject_invalid_inputs() -> None:
    assert validate_package_name("com.android.settings") == "com.android.settings"
    with pytest.raises(ValidationError):
        validate_package_name("com.bad;rm -rf /")

    assert validate_uri("https://example.com/a?x=1&y=2")
    assert validate_uri("content://media/external/images/media/42")
    with pytest.raises(ValidationError):
        validate_uri("https://example.com/a\nb")
    with pytest.raises(ValidationError):
        validate_uri("not-a-uri")

    assert validate_device_path("/sdcard/DCIM/Phontrol/test file.mp4")
    with pytest.raises(ValidationError):
        validate_device_path("/sdcard/bad\npath")


def test_compute_device_key_hardware_vs_placeholder() -> None:
    k1, avail1 = compute_device_key("SER123456789", "SER123456789")
    k2, avail2 = compute_device_key("SER123456789", "192.168.1.50:5555")
    assert avail1 is True and avail2 is True
    assert k1 == k2
    assert k1.startswith("hw_")

    k3, avail3 = compute_device_key("unknown", "192.168.1.50:5555")
    assert avail3 is False
    assert k3.startswith("tr_")
