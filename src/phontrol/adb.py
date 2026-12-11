from __future__ import annotations

import hashlib
import os
import re
import shlex
import shutil
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

from phontrol.errors import DeviceError, PhontrolError, ValidationError

PACKAGE_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z0-9_]+)+$")
URI_SCHEME_RE = re.compile(r"^(?:[A-Za-z][A-Za-z0-9+.-]*://|tel:|mailto:|geo:)")
PLACEHOLDER_SERIALS = {"", "unknown", "0123456789abcdef", "emulator"}
STAYON_MAP = {
    "off": "0",
    "ac": "1",
    "usb": "2",
    "wireless": "4",
    "true": "7",
}
STAYON_REVERSE = {v: k for k, v in STAYON_MAP.items()}


@dataclass(frozen=True)
class AdbEndpoint:
    host: str
    port: int


@dataclass(frozen=True)
class AdbDeviceInfo:
    serial: str
    state: str
    model: str = ""
    product: str = ""
    transport_id: str = ""

    def to_dict(self) -> dict[str, str]:
        return {
            "serial": self.serial,
            "state": self.state,
            "model": self.model,
            "product": self.product,
            "transport_id": self.transport_id,
        }


@dataclass(frozen=True)
class ResolvedDevice:
    serial: str
    device_key: str
    hardware_serial: str
    hardware_id_available: bool
    endpoint: AdbEndpoint


def resolve_adb_endpoint(env: dict[str, str] | None = None) -> AdbEndpoint:
    """Resolve one TCP host/port endpoint shared by adb CLI and adbutils."""
    source = os.environ if env is None else env
    raw_socket = source.get("ADB_SERVER_SOCKET", "").strip()
    if raw_socket:
        if not raw_socket.startswith("tcp:"):
            raise ValidationError(
                "unsupported_adb_socket",
                f"ADB_SERVER_SOCKET={raw_socket!r} is unsupported; only tcp:<host>:<port> works "
                "across both adb and adbutils.",
            )
        rest = raw_socket[4:]
        if ":" not in rest:
            raise ValidationError(
                "unsupported_adb_socket",
                f"Malformed ADB_SERVER_SOCKET={raw_socket!r}; expected tcp:<host>:<port>.",
            )
        host, port_str = rest.rsplit(":", 1)
        if not host:
            host = "127.0.0.1"
        if not port_str.isdigit() or not (1 <= int(port_str) <= 65535):
            raise ValidationError(
                "unsupported_adb_socket",
                f"Invalid port in ADB_SERVER_SOCKET={raw_socket!r}.",
            )
        return AdbEndpoint(host=host, port=int(port_str))

    host = source.get("ANDROID_ADB_SERVER_HOST", "").strip() or "127.0.0.1"
    port_raw = source.get("ANDROID_ADB_SERVER_PORT", "").strip() or "5037"
    if not port_raw.isdigit() or not (1 <= int(port_raw) <= 65535):
        raise ValidationError(
            "invalid_adb_port",
            f"Invalid ANDROID_ADB_SERVER_PORT={port_raw!r}.",
        )
    return AdbEndpoint(host=host, port=int(port_raw))


def quote_shell_args(args: list[str]) -> str:
    """Safely quote a structured command for Android /system/bin/sh -c."""
    for arg in args:
        if "\x00" in arg:
            raise ValidationError("invalid_argument", "NUL bytes are not allowed in device arguments.")
    return " ".join(shlex.quote(arg) for arg in args)


def validate_package_name(pkg: str) -> str:
    if not PACKAGE_RE.match(pkg):
        raise ValidationError("invalid_package", f"Invalid Android package name: {pkg!r}")
    return pkg


def validate_uri(uri: str) -> str:
    if not uri or any(ch in uri for ch in ("\x00", "\r", "\n")):
        raise ValidationError("invalid_uri", f"Invalid URI (empty or contains control chars): {uri!r}")
    if not URI_SCHEME_RE.match(uri):
        raise ValidationError(
            "invalid_uri",
            f"URI must start with a valid scheme (e.g. https://, content://, myapp://): {uri!r}",
        )
    return uri


def validate_device_path(path: str) -> str:
    if not path or any(ch in path for ch in ("\x00", "\r", "\n")):
        raise ValidationError("invalid_path", f"Invalid device path: {path!r}")
    return path


def compute_device_key(hardware_serial: str, transport_serial: str) -> tuple[str, bool]:
    cleaned = hardware_serial.strip()
    if cleaned and cleaned.lower() not in PLACEHOLDER_SERIALS:
        digest = hashlib.sha256(cleaned.encode("utf-8")).hexdigest()[:16]
        return f"hw_{digest}", True
    digest = hashlib.sha256(transport_serial.encode("utf-8")).hexdigest()[:16]
    return f"tr_{digest}", False


def _adb_binary() -> str:
    found = shutil.which("adb")
    if found is None:
        raise PhontrolError(
            "adb_not_found",
            "adb not found on PATH. Install with `brew install android-platform-tools`.",
        )
    return found


def _adb_env() -> dict[str, str]:
    env = dict(os.environ)
    env.pop("ADB_SERVER_SOCKET", None)
    return env


class AdbClient:
    """Safe, endpoint-pinned wrapper around the adb CLI."""

    def __init__(self, endpoint: AdbEndpoint | None = None) -> None:
        self.endpoint = endpoint or resolve_adb_endpoint()
        self._bin = _adb_binary()

    def _base_cmd(self, serial: str | None = None) -> list[str]:
        cmd = [self._bin, "-H", self.endpoint.host, "-P", str(self.endpoint.port)]
        if serial:
            cmd.extend(["-s", serial])
        return cmd

    def run(
        self,
        args: list[str],
        serial: str | None = None,
        timeout: float = 30.0,
        check: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [*self._base_cmd(serial), *args]
        try:
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                timeout=max(0.5, timeout),
                env=_adb_env(),
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            raise PhontrolError("adb_timeout", f"adb timed out after {timeout:.1f}s: {' '.join(args[:3])}") from exc
        if check and proc.returncode != 0:
            msg = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            raise PhontrolError("adb_error", f"adb failed: {msg}")
        return proc

    def run_bytes(
        self,
        args: list[str],
        serial: str | None = None,
        timeout: float = 15.0,
    ) -> bytes:
        cmd = [*self._base_cmd(serial), *args]
        try:
            proc = subprocess.run(
                cmd,
                capture_output=True,
                timeout=max(0.5, timeout),
                env=_adb_env(),
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            raise PhontrolError("adb_timeout", f"adb timed out after {timeout:.1f}s.") from exc
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", errors="replace").strip()
            raise PhontrolError("adb_error", f"adb failed: {err or f'exit {proc.returncode}'}")
        return proc.stdout

    def shell_args(
        self,
        serial: str,
        args: list[str],
        timeout: float = 20.0,
        check: bool = True,
    ) -> str:
        """Execute a structured remote command with POSIX single-quoting on every arg."""
        quoted = quote_shell_args(args)
        return self.run(["shell", quoted], serial=serial, timeout=timeout, check=check).stdout

    def shell_raw(
        self,
        serial: str,
        command: str,
        timeout: float = 30.0,
        check: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        """Execute a raw shell string (reserved for explicit `shell` command and internal pipelines)."""
        return self.run(["shell", command], serial=serial, timeout=timeout, check=check)

    def list_devices(self, timeout: float = 10.0) -> list[AdbDeviceInfo]:
        out = self.run(["devices", "-l"], timeout=timeout).stdout
        devices: list[AdbDeviceInfo] = []
        for line in out.splitlines():
            stripped = line.strip()
            if not stripped or stripped.startswith("List of devices"):
                continue
            parts = stripped.split()
            if len(parts) < 2:
                continue
            serial, state = parts[0], parts[1]
            meta: dict[str, str] = {}
            for token in parts[2:]:
                if ":" in token:
                    k, v = token.split(":", 1)
                    meta[k] = v
            devices.append(
                AdbDeviceInfo(
                    serial=serial,
                    state=state,
                    model=meta.get("model", ""),
                    product=meta.get("product", ""),
                    transport_id=meta.get("transport_id", ""),
                )
            )
        return devices

    def getprop(self, serial: str, prop: str, timeout: float = 5.0) -> str:
        return self.shell_args(serial, ["getprop", prop], timeout=timeout, check=False).strip()

    def resolve_device(self, serial_flag: str | None = None, timeout: float = 10.0) -> ResolvedDevice:
        devices = self.list_devices(timeout=timeout)
        online = [d for d in devices if d.state == "device"]
        requested = (serial_flag or "").strip() or os.environ.get("PHONTROL_SERIAL", "").strip()

        if requested:
            match = next((d for d in online if d.serial == requested), None)
            if match is None:
                known = [f"{d.serial} ({d.state})" for d in devices]
                detail = ", ".join(known) if known else "none"
                raise DeviceError(
                    "device_unavailable",
                    f"Requested device {requested!r} is not online. Attached devices: {detail}.",
                )
            chosen = match.serial
        else:
            if not online:
                if devices:
                    states = ", ".join(f"{d.serial}={d.state}" for d in devices)
                    raise DeviceError(
                        "device_unavailable",
                        f"No online Android devices (attached: {states}). Authorize USB debugging.",
                    )
                raise DeviceError("device_unavailable", "No Android devices connected via ADB.")
            if len(online) > 1:
                choices = ", ".join(f"{d.serial} ({d.model or d.product or 'unknown'})" for d in online)
                raise DeviceError(
                    "device_ambiguous",
                    f"Multiple devices connected; pass -s/--serial or set PHONTROL_SERIAL: {choices}",
                )
            chosen = online[0].serial

        hw = self.getprop(chosen, "ro.serialno", timeout=min(timeout, 5.0))
        if not hw or hw.lower() in PLACEHOLDER_SERIALS:
            hw = self.getprop(chosen, "ro.boot.serialno", timeout=min(timeout, 5.0))
        device_key, hw_available = compute_device_key(hw, chosen)
        return ResolvedDevice(
            serial=chosen,
            device_key=device_key,
            hardware_serial=hw if hw_available else "",
            hardware_id_available=hw_available,
            endpoint=self.endpoint,
        )

    def screen_meta(self, serial: str, timeout: float = 8.0) -> dict[str, object]:
        """Fetch foreground app/window, display size, rotation, wakefulness, and lock state."""
        size_out = self.shell_args(serial, ["wm", "size"], timeout=timeout, check=False)
        phys_w, phys_h = 0, 0
        for line in size_out.splitlines():
            m = re.search(r"(\d+)x(\d+)", line)
            if m:
                phys_w, phys_h = int(m.group(1)), int(m.group(2))

        win_out = self.shell_args(serial, ["dumpsys", "window"], timeout=timeout, check=False)
        power_out = self.shell_args(serial, ["dumpsys", "power"], timeout=timeout, check=False)

        awake = "mWakefulness=Awake" in power_out or "Display Power: state=ON" in power_out
        locked = (
            "isKeyguardShowing=true" in win_out
            or "mDreamingLockscreen=true" in win_out
            or "mShowingLockscreen=true" in win_out
        )

        focus_window = ""
        app_pkg = ""
        m_focus = re.search(r"mCurrentFocus=Window\{[^\s]+\s+\w+\s+([^\}\s]+)", win_out)
        if m_focus:
            focus_window = m_focus.group(1)
            if "/" in focus_window:
                app_pkg = focus_window.split("/", 1)[0]
            elif "." in focus_window:
                app_pkg = focus_window

        rotation = 0
        m_rot = re.search(r"mCurrentRotation=ROTATION_(\d+)", win_out)
        if m_rot:
            deg = int(m_rot.group(1))
            rotation = (deg // 90) % 4
        else:
            m_rot2 = re.search(
                r"SurfaceOrientation:\s*(\d)",
                self.shell_args(serial, ["dumpsys", "input"], timeout=timeout, check=False),
            )
            if m_rot2:
                rotation = int(m_rot2.group(1)) % 4

        width, height = (phys_h, phys_w) if rotation in (1, 3) else (phys_w, phys_h)
        return {
            "width": width,
            "height": height,
            "physical_width": phys_w,
            "physical_height": phys_h,
            "rotation": rotation,
            "app_pkg": app_pkg,
            "focus_window": focus_window,
            "awake": awake,
            "locked": locked,
        }

    def wake(self, serial: str, timeout: float = 10.0) -> dict[str, object]:
        self.shell_args(serial, ["input", "keyevent", "KEYCODE_WAKEUP"], timeout=timeout)
        time.sleep(0.4)
        meta = self.screen_meta(serial, timeout=timeout)
        if meta["locked"]:
            w = int(meta["width"]) or 720
            h = int(meta["height"]) or 1560
            self.shell_args(
                serial,
                [
                    "input",
                    "swipe",
                    str(w // 2),
                    str(int(h * 0.85)),
                    str(w // 2),
                    str(int(h * 0.2)),
                    "250",
                ],
                timeout=timeout,
            )
            time.sleep(0.5)
            meta = self.screen_meta(serial, timeout=timeout)
        if meta["locked"]:
            raise PhontrolError(
                "device_locked",
                "Device is still locked (PIN/pattern/biometric lock). "
                "Remove screen lock on dedicated automation devices.",
            )
        return meta

    def set_stayon(self, serial: str, mode: str, timeout: float = 8.0) -> dict[str, str]:
        if mode not in STAYON_MAP:
            raise ValidationError("invalid_stayon", f"Invalid stayon mode: {mode!r}")
        prev_raw = self.shell_args(
            serial, ["settings", "get", "global", "stay_on_while_plugged_in"], timeout=timeout
        ).strip()
        new_raw = STAYON_MAP[mode]
        self.shell_args(
            serial,
            ["settings", "put", "global", "stay_on_while_plugged_in", new_raw],
            timeout=timeout,
        )
        return {
            "previous": STAYON_REVERSE.get(prev_raw, prev_raw),
            "previous_raw": prev_raw,
            "current": mode,
            "current_raw": new_raw,
        }

    def device_wifi_ip(self, serial: str, timeout: float = 8.0) -> str:
        out = self.shell_args(serial, ["ip", "-f", "inet", "addr", "show", "wlan0"], timeout=timeout, check=False)
        m = re.search(r"inet\s+(\d+\.\d+\.\d+\.\d+)/", out)
        if m:
            return m.group(1)
        route = self.shell_args(serial, ["ip", "route"], timeout=timeout, check=False)
        m2 = re.search(r"src\s+(\d+\.\d+\.\d+\.\d+)", route)
        if m2:
            return m2.group(1)
        raise PhontrolError("wifi_ip_not_found", "Could not determine device Wi-Fi IP address.")

    def wifi_enable(self, resolved: ResolvedDevice, port: int = 5555) -> dict[str, object]:
        if not (1024 <= port <= 65535):
            raise ValidationError("invalid_port", f"Port must be between 1024 and 65535, got {port}.")
        if ":" in resolved.serial:
            raise ValidationError("already_wifi", f"Device {resolved.serial} is already connected over TCP/IP.")
        ip = self.device_wifi_ip(resolved.serial)
        target = f"{ip}:{port}"
        self.run(["tcpip", str(port)], serial=resolved.serial, timeout=15.0)
        time.sleep(1.5)
        try:
            conn_out = self.run(["connect", target], timeout=10.0).stdout.strip()
            if "connected" not in conn_out.lower():
                raise PhontrolError("wifi_connect_failed", f"adb connect {target} failed: {conn_out}")
            if resolved.hardware_id_available:
                remote_hw = self.getprop(target, "ro.serialno", timeout=5.0)
                if remote_hw != resolved.hardware_serial:
                    self.run(["disconnect", target], timeout=5.0, check=False)
                    raise PhontrolError(
                        "wifi_identity_mismatch",
                        f"Device at {target} reported ro.serialno={remote_hw!r}, "
                        f"expected {resolved.hardware_serial!r}.",
                    )
        except PhontrolError:
            self.run(["usb"], serial=resolved.serial, timeout=10.0, check=False)
            raise
        return {
            "usb_serial": resolved.serial,
            "wifi_serial": target,
            "ip": ip,
            "port": port,
            "warning": "ADB over TCP/IP is unencrypted on your local network. Use only on trusted Wi-Fi or Tailscale.",
        }

    def wifi_disable(self, serial: str, recorded_wifi_serial: str = "") -> dict[str, object]:
        # Shut down device-side TCP listener FIRST while a transport is active.
        self.run(["usb"], serial=serial, timeout=10.0)
        time.sleep(0.5)
        to_disconnect = serial if ":" in serial else recorded_wifi_serial
        if to_disconnect and ":" in to_disconnect:
            self.run(["disconnect", to_disconnect], timeout=8.0, check=False)
        return {"restored_usb": True, "disconnected": to_disconnect or None}

    def open_uri(
        self,
        serial: str,
        uri: str,
        mime: str | None = None,
        pkg: str | None = None,
        timeout: float = 15.0,
    ) -> str:
        validate_uri(uri)
        args = ["am", "start", "-a", "android.intent.action.VIEW", "-d", uri]
        if mime:
            if any(ch in mime for ch in ("\x00", "\r", "\n")):
                raise ValidationError("invalid_mime", f"Invalid MIME type: {mime!r}")
            args.extend(["-t", mime])
        if uri.startswith("content://"):
            args.append("--grant-read-uri-permission")
        if pkg:
            validate_package_name(pkg)
            args.extend(["-p", pkg])
        out = self.shell_args(serial, args, timeout=timeout)
        if "Error:" in out or "Exception" in out:
            raise PhontrolError("open_failed", f"Failed to open URI: {out.strip()}")
        return out.strip()

    def push_file(self, serial: str, local_path: Path, remote_path: str, timeout: float = 60.0) -> None:
        validate_device_path(remote_path)
        if not local_path.exists() or not local_path.is_file():
            raise ValidationError("file_not_found", f"Local file not found: {local_path}")
        parent = str(Path(remote_path).parent)
        self.shell_args(serial, ["mkdir", "-p", parent], timeout=10.0)
        self.run(["push", str(local_path), remote_path], serial=serial, timeout=timeout)

    def pull_file(self, serial: str, remote_path: str, local_path: Path, timeout: float = 60.0) -> None:
        validate_device_path(remote_path)
        local_path.parent.mkdir(parents=True, exist_ok=True)
        self.run(["pull", remote_path, str(local_path)], serial=serial, timeout=timeout)
