from __future__ import annotations

import json
from pathlib import Path

from click.testing import CliRunner

from phontrol.cli import cli
from phontrol.errors import EXIT_USAGE


def test_cli_help_and_json_error_envelope(tmp_path: Path) -> None:
    runner = CliRunner()
    res = runner.invoke(cli, ["--help"])
    assert res.exit_code == 0
    assert "phontrol" in res.output

    # Missing image for host-only `ocr` returns structured JSON error with device-independent envelope.
    res_err = runner.invoke(cli, ["--json", "ocr", str(tmp_path / "does-not-exist.png")])
    assert res_err.exit_code == 1
    payload = json.loads(res_err.output)
    assert payload["ok"] is False
    assert payload["command"] == "ocr"
    assert payload["error"]["code"] == "file_not_found"


def test_cli_unsupported_adb_socket_exits_2(monkeypatch: object) -> None:
    runner = CliRunner()
    res = runner.invoke(
        cli,
        ["--json", "devices"],
        env={"ADB_SERVER_SOCKET": "localfilesystem:/tmp/bad.sock"},
    )
    assert res.exit_code == EXIT_USAGE
    payload = json.loads(res.output)
    assert payload["ok"] is False
    assert payload["error"]["code"] == "unsupported_adb_socket"


def test_cli_shell_nonzero_json_returns_failure_envelope(monkeypatch: object) -> None:
    import subprocess

    from phontrol.adb import AdbEndpoint, ResolvedDevice

    class StubAdb:
        def resolve_device(self, serial: str | None = None, timeout: float = 10.0) -> ResolvedDevice:
            return ResolvedDevice("S1", "hw_1234", "S1", True, AdbEndpoint("127.0.0.1", 5037))

        def shell_raw(
            self, serial: str, cmd: str, timeout: float = 60.0, check: bool = False
        ) -> subprocess.CompletedProcess[str]:
            return subprocess.CompletedProcess(["adb"], 7, "", "failed")

    monkeypatch.setattr("phontrol.cli.AdbClient", StubAdb)  # type: ignore[attr-defined]
    runner = CliRunner()
    res = runner.invoke(cli, ["--json", "shell", "false"])
    assert res.exit_code == 1
    payload = json.loads(res.output)
    assert payload["ok"] is False
    assert payload["command"] == "shell"
    assert payload["error"]["code"] == "shell_failed"
    assert payload["error"]["returncode"] == 7


def test_cli_valid_tcp_socket_ignores_invalid_lower_priority_port_at_import() -> None:
    import subprocess
    import sys

    proc = subprocess.run(
        [sys.executable, "-m", "phontrol.cli", "--help"],
        capture_output=True,
        text=True,
        env={"ADB_SERVER_SOCKET": "tcp:127.0.0.1:5037", "ANDROID_ADB_SERVER_PORT": "invalid"},
        check=False,
    )
    assert proc.returncode == 0
    assert "phontrol" in proc.stdout
