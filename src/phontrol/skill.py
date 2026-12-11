from __future__ import annotations

import importlib.resources
import os
import tempfile
from pathlib import Path
from typing import Any

from phontrol.errors import PhontrolError, ValidationError

SKILL_OWNER_MARKER = "name: phontrol"


def load_bundled_skill() -> str:
    """Read the packaged SKILL.md resource bundled inside the phontrol wheel."""
    resource = importlib.resources.files("phontrol.data").joinpath("SKILL.md")
    return resource.read_text(encoding="utf-8")


def _target_paths(target: str, home: Path | None = None) -> list[Path]:
    root = home if home is not None else Path.home()
    if target == "agents":
        return [root / ".agents" / "skills" / "phontrol" / "SKILL.md"]
    if target == "claude":
        return [root / ".claude" / "skills" / "phontrol" / "SKILL.md"]
    if target == "both":
        return [
            root / ".agents" / "skills" / "phontrol" / "SKILL.md",
            root / ".claude" / "skills" / "phontrol" / "SKILL.md",
        ]
    raise ValidationError("invalid_target", f"Invalid skill install target: {target!r}")


def _has_symlink_ancestor(path: Path, stop_at: Path) -> Path | None:
    """Return the first symlink component from path up to (excluding) stop_at."""
    cur = path
    while cur != stop_at and cur != cur.parent:
        if cur.is_symlink():
            return cur
        cur = cur.parent
    return None


def _is_owned_skill(path: Path) -> bool:
    """Return True only if path starts with a closed YAML frontmatter block declaring top-level `name: phontrol`."""
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return False
    if not lines or lines[0].strip() != "---":
        return False
    closed = False
    top_level_names: list[str] = []
    for line in lines[1:40]:
        if line == "---":
            closed = True
            break
        if line.startswith("name:"):
            top_level_names.append(line.strip())
    return closed and top_level_names == [SKILL_OWNER_MARKER]


def install_skill(
    target: str = "agents",
    force: bool = False,
    home: Path | None = None,
) -> dict[str, Any]:
    """Preflight and install the bundled SKILL.md into agent skill directory(s)."""
    root = home if home is not None else Path.home()
    destinations = _target_paths(target, home=root)
    content = load_bundled_skill()

    # Preflight ALL destinations before mutating any file (prevents partial installs on conflict).
    for dest in destinations:
        sym = _has_symlink_ancestor(dest, stop_at=root)
        if sym is not None and not force:
            raise PhontrolError(
                "symlink_conflict",
                f"Refusing to follow symlink at {sym} while installing {dest}. Pass --force to override.",
            )
        if dest.exists() and not dest.is_symlink():
            if dest.is_dir():
                raise PhontrolError("path_conflict", f"Destination is a directory: {dest}")
            if not _is_owned_skill(dest) and not force:
                raise PhontrolError(
                    "file_exists",
                    f"Existing non-phontrol file at {dest}. Pass --force to overwrite.",
                )

    installed: list[str] = []
    for dest in destinations:
        if dest.is_symlink() and force:
            dest.unlink()
        dest.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=dest.parent,
            prefix=".phontrol-skill-",
            delete=False,
        ) as tmp_fh:
            tmp_fh.write(content)
            tmp_fh.flush()
            os.fsync(tmp_fh.fileno())
            tmp_path = Path(tmp_fh.name)
        try:
            os.replace(tmp_path, dest)
        except Exception:
            tmp_path.unlink(missing_ok=True)
            raise
        installed.append(str(dest))

    return {"target": target, "installed": installed, "bytes": len(content.encode("utf-8"))}
