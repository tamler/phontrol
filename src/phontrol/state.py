from __future__ import annotations

import contextlib
import fcntl
import json
import os
import sys
import time
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from phontrol.errors import PhontrolError
from phontrol.screen import Element, ScreenSnapshot

SCHEMA_VERSION = 1


def resolve_state_dir(override: Path | None = None) -> Path:
    if override is not None:
        return override
    env = os.environ.get("PHONTROL_STATE_DIR", "").strip()
    if env:
        return Path(env)
    xdg = os.environ.get("XDG_STATE_HOME", "").strip()
    if xdg:
        return Path(xdg) / "phontrol"
    return Path.home() / ".local" / "state" / "phontrol"


def atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.parent / f".{path.name}.{os.getpid()}.tmp"
    with tmp_path.open("w", encoding="utf-8") as fh:
        fh.write(text)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp_path, path)


def atomic_write_json(path: Path, data: dict[str, Any]) -> None:
    atomic_write_text(path, json.dumps(data, ensure_ascii=False, indent=2) + "\n")


def read_json_optional(path: Path) -> tuple[dict[str, Any] | None, bool]:
    """Return (data, corrupt). Missing file -> (None, False); invalid JSON -> (None, True)."""
    if not path.exists():
        return None, False
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None, True
    if not isinstance(raw, dict):
        return None, True
    return raw, False


@dataclass
class RefsState:
    schema_version: int = SCHEMA_VERSION
    device_key: str = ""
    epoch: int = 1
    gen: int = 0
    next_ref: int = 1
    ref_map: dict[str, dict[str, int]] = field(default_factory=dict)
    ref_details: dict[str, dict[str, Any]] = field(default_factory=dict)
    sessions: dict[str, dict[str, Any]] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "device_key": self.device_key,
            "epoch": self.epoch,
            "gen": self.gen,
            "next_ref": self.next_ref,
            "ref_map": self.ref_map,
            "ref_details": self.ref_details,
            "sessions": self.sessions,
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any], device_key: str, epoch: int) -> RefsState | None:
        if data.get("schema_version") != SCHEMA_VERSION:
            return None
        if data.get("device_key") != device_key or data.get("epoch") != epoch:
            return None
        return cls(
            schema_version=SCHEMA_VERSION,
            device_key=device_key,
            epoch=epoch,
            gen=int(data.get("gen", 0)),
            next_ref=int(data.get("next_ref", 1)),
            ref_map=dict(data.get("ref_map", {})),
            ref_details=dict(data.get("ref_details", {})),
            sessions=dict(data.get("sessions", {})),
        )


class DeviceStateStore:
    """Manages per-device lock, epoch, refs, recorder, IME, and Wi-Fi journals."""

    def __init__(self, state_dir: Path, device_key: str) -> None:
        self.state_dir = state_dir
        self.device_key = device_key
        self.state_dir.mkdir(parents=True, exist_ok=True)

    @property
    def lock_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.lock"

    @property
    def epoch_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.epoch"

    @property
    def refs_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.refs.json"

    @property
    def record_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.record.json"

    @property
    def ime_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.ime.json"

    @property
    def wifi_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.wifi.json"

    @property
    def session_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.session.json"

    @property
    def macro_path(self) -> Path:
        return self.state_dir / f"{self.device_key}.macro.json"

    @contextlib.contextmanager
    def lock(self, timeout: float = 30.0) -> Iterator[None]:
        deadline = time.monotonic() + max(0.0, timeout)
        with self.lock_path.open("a+", encoding="utf-8") as fh:
            while True:
                try:
                    fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() >= deadline:
                        raise PhontrolError(
                            "lock_timeout",
                            f"Timed out waiting {timeout:.1f}s for device lock ({self.device_key}).",
                        ) from None
                    time.sleep(min(0.05, max(0.005, deadline - time.monotonic())))
            try:
                yield
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)

    def read_epoch(self) -> int:
        if not self.epoch_path.exists():
            atomic_write_text(self.epoch_path, "1\n")
            return 1
        try:
            value = int(self.epoch_path.read_text(encoding="utf-8").strip())
            if value >= 1:
                return value
        except (OSError, ValueError):
            pass
        fallback = int(time.time() * 1000)
        atomic_write_text(self.epoch_path, f"{fallback}\n")
        return fallback

    def bump_epoch(self) -> int:
        current = self.read_epoch()
        nxt = current + 1
        atomic_write_text(self.epoch_path, f"{nxt}\n")
        return nxt

    def load_refs(self) -> RefsState:
        epoch = self.read_epoch()
        raw, corrupt = read_json_optional(self.refs_path)
        if raw is None and not corrupt:
            return RefsState(device_key=self.device_key, epoch=epoch)
        if corrupt or raw is None:
            new_epoch = self.bump_epoch()
            sys.stderr.write(f"Warning: corrupt state file {self.refs_path}; reset to epoch {new_epoch}.\n")
            fresh = RefsState(device_key=self.device_key, epoch=new_epoch)
            self.save_refs(fresh)
            return fresh
        parsed = RefsState.from_dict(raw, device_key=self.device_key, epoch=epoch)
        if parsed is None:
            new_epoch = self.bump_epoch()
            sys.stderr.write(f"Warning: incompatible state file {self.refs_path}; reset to epoch {new_epoch}.\n")
            fresh = RefsState(device_key=self.device_key, epoch=new_epoch)
            self.save_refs(fresh)
            return fresh
        return parsed

    def save_refs(self, state: RefsState) -> None:
        atomic_write_json(self.refs_path, state.to_dict())

    def reset_refs(self) -> int:
        """Reset only refs/sessions and bump monotonic epoch (preserves recorder/IME state)."""
        new_epoch = self.bump_epoch()
        fresh = RefsState(device_key=self.device_key, epoch=new_epoch)
        self.save_refs(fresh)
        return new_epoch

    def update_ref_details(
        self,
        state: RefsState,
        snapshot: ScreenSnapshot,
        elements: list[Element],
    ) -> None:
        details = dict(state.ref_details)
        base_totals: dict[str, int] = {}
        for elem in elements:
            if not elem.ref or elem.source != "tree":
                continue
            base = "\x00".join(
                [snapshot.app_pkg, str(snapshot.rotation), elem.role, elem.label, elem.resource_id, elem.path]
            )
            base_totals[base] = base_totals.get(base, 0) + 1

        for elem in elements:
            if not elem.ref or elem.source != "tree":
                continue
            base = "\x00".join(
                [snapshot.app_pkg, str(snapshot.rotation), elem.role, elem.label, elem.resource_id, elem.path]
            )
            details[elem.ref] = {
                "device_key": self.device_key,
                "epoch": state.epoch,
                "gen": state.gen,
                "app_pkg": snapshot.app_pkg,
                "focus_window": snapshot.focus_window,
                "rotation": snapshot.rotation,
                "role": elem.role,
                "label": elem.label,
                "resource_id": elem.resource_id,
                "path": elem.path,
                "dup_index": elem.dup_index,
                "dup_count": base_totals[base],
                "bounds": elem.bounds.to_dict(),
                "identity_key": elem.identity_key(snapshot.app_pkg, snapshot.rotation),
            }
        # Keep ref_details bounded to active refs in ref_map
        active_refs = {f"{state.epoch}.{int(v['ref'])}" for v in state.ref_map.values()}
        state.ref_details = {k: v for k, v in details.items() if k in active_refs}

    def save_session_baseline(
        self,
        state: RefsState,
        session: str,
        snapshot: ScreenSnapshot,
        shown_tree: list[Element],
        shown_ocr: list[Element],
        ocr_enabled: bool,
        max_elements: int | None,
        truncated: bool,
    ) -> None:
        state.sessions[session] = {
            "epoch": state.epoch,
            "gen": state.gen,
            "app_pkg": snapshot.app_pkg,
            "rotation": snapshot.rotation,
            "width": snapshot.width,
            "height": snapshot.height,
            "locked": snapshot.locked,
            "ocr_enabled": ocr_enabled,
            "max_elements": max_elements,
            "truncated": truncated,
            "tree_lines": {elem.ref: elem.render_line() for elem in shown_tree if elem.ref},
            "ocr_lines": [elem.render_line() for elem in shown_ocr],
        }

    # --- Separate durable journals ---

    def load_record(self) -> dict[str, Any] | None:
        raw, _ = read_json_optional(self.record_path)
        return raw

    def save_record(self, data: dict[str, Any]) -> None:
        atomic_write_json(self.record_path, data)

    def clear_record(self) -> None:
        if self.record_path.exists():
            self.record_path.unlink()

    def load_ime(self) -> dict[str, Any] | None:
        raw, _ = read_json_optional(self.ime_path)
        return raw

    def save_ime(self, data: dict[str, Any]) -> None:
        atomic_write_json(self.ime_path, data)

    def clear_ime(self) -> None:
        if self.ime_path.exists():
            self.ime_path.unlink()

    def load_wifi(self) -> dict[str, Any] | None:
        raw, _ = read_json_optional(self.wifi_path)
        return raw

    def save_wifi(self, data: dict[str, Any]) -> None:
        atomic_write_json(self.wifi_path, data)

    def clear_wifi(self) -> None:
        if self.wifi_path.exists():
            self.wifi_path.unlink()

    def load_session(self) -> dict[str, Any] | None:
        raw, _ = read_json_optional(self.session_path)
        return raw

    def save_session(self, data: dict[str, Any]) -> None:
        atomic_write_json(self.session_path, data)

    def clear_session(self) -> None:
        if self.session_path.exists():
            self.session_path.unlink()

    def load_macro(self) -> dict[str, Any] | None:
        raw, _ = read_json_optional(self.macro_path)
        return raw

    def save_macro(self, data: dict[str, Any]) -> None:
        atomic_write_json(self.macro_path, data)

    def clear_macro(self) -> None:
        if self.macro_path.exists():
            self.macro_path.unlink()
