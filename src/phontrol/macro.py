from __future__ import annotations

import json
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

from phontrol.batch import MAX_BATCH_STEPS, execute_batch, parse_batch_document
from phontrol.errors import PhontrolError, ValidationError
from phontrol.state import DeviceStateStore, atomic_write_json

if TYPE_CHECKING:
    from phontrol.driver import PhoneDriver

MACRO_SCHEMA_VERSION = 1


def macro_start(
    store: DeviceStateStore,
    out_path: Path,
    overwrite: bool = False,
) -> dict[str, Any]:
    """Begin recording CLI actions into a `batch`-compatible JSON macro file."""
    existing = store.load_macro()
    if existing is not None:
        raise PhontrolError(
            "macro_already_active",
            f"Macro recording is already active ({existing.get('output_path')}). "
            "Run `phontrol macro stop` (or `--discard`) first.",
        )
    resolved = out_path.expanduser().resolve()
    if resolved.exists() and not overwrite:
        raise ValidationError(
            "file_exists",
            f"Macro file already exists: {resolved}. Pass --overwrite to replace it.",
        )
    resolved.parent.mkdir(parents=True, exist_ok=True)
    journal: dict[str, Any] = {
        "schema_version": MACRO_SCHEMA_VERSION,
        "output_path": str(resolved),
        "overwrite": overwrite,
        "started_at": time.time(),
        "steps": [],
        "dropped_steps": 0,
    }
    store.save_macro(journal)
    return {
        "recording": True,
        "output_path": str(resolved),
        "step_count": 0,
    }


def macro_record_step(store: DeviceStateStore, step: dict[str, Any]) -> bool:
    """Append a single validated step to the active macro journal, if recording."""
    journal = store.load_macro()
    if journal is None:
        return False
    steps = list(journal.get("steps", []))
    if len(steps) >= MAX_BATCH_STEPS:
        dropped = int(journal.get("dropped_steps", 0)) + 1
        journal["dropped_steps"] = dropped
        store.save_macro(journal)
        sys.stderr.write(f"Warning: macro reached {MAX_BATCH_STEPS}-step cap; step not recorded (dropped={dropped}).\n")
        return False
    steps.append(step)
    journal["steps"] = steps
    store.save_macro(journal)
    return True


def macro_status(store: DeviceStateStore) -> dict[str, Any]:
    journal = store.load_macro()
    if journal is None:
        return {"active": False}
    steps = journal.get("steps", [])
    dropped = int(journal.get("dropped_steps", 0))
    return {
        "active": True,
        "output_path": journal.get("output_path"),
        "step_count": len(steps) if isinstance(steps, list) else 0,
        "dropped_steps": dropped,
        "truncated": dropped > 0,
        "started_at": journal.get("started_at"),
    }


def macro_stop(
    store: DeviceStateStore,
    discard: bool = False,
    overwrite: bool = False,
    allow_truncated: bool = False,
) -> dict[str, Any]:
    """Finalize and write the active macro file (or discard it)."""
    journal = store.load_macro()
    if journal is None:
        raise PhontrolError("no_active_macro", "No macro recording is active.")

    out_path = Path(str(journal["output_path"]))
    steps = list(journal.get("steps", []))
    dropped = int(journal.get("dropped_steps", 0))

    if discard:
        store.clear_macro()
        return {
            "discarded": True,
            "output_path": str(out_path),
            "step_count": len(steps),
            "dropped_steps": dropped,
        }

    if not steps:
        store.clear_macro()
        raise ValidationError(
            "empty_macro",
            "No steps were recorded before stopping. Journal cleared; nothing written.",
        )

    if dropped > 0 and not allow_truncated:
        raise PhontrolError(
            "macro_truncated",
            f"Macro hit the {MAX_BATCH_STEPS}-step limit and dropped {dropped} step(s). "
            "Pass --allow-truncated to save the first 100 steps or --discard to abandon.",
        )

    allow_overwrite = overwrite or bool(journal.get("overwrite", False))
    if out_path.exists() and not allow_overwrite:
        raise ValidationError(
            "file_exists",
            f"Macro file now exists at {out_path}. Pass --overwrite to replace it (recording preserved).",
        )

    doc = {
        "schema_version": MACRO_SCHEMA_VERSION,
        "recorded_at": time.time(),
        "steps": steps,
    }
    # Validate before writing so every saved macro is guaranteed replayable.
    parse_batch_document(json.dumps(doc))
    atomic_write_json(out_path, doc)
    store.clear_macro()
    return {
        "saved": True,
        "output_path": str(out_path),
        "step_count": len(steps),
        "dropped_steps": dropped,
    }


def macro_run(
    driver: PhoneDriver | None,
    path: Path,
    dry_run: bool = False,
    continue_on_error: bool = False,
) -> tuple[dict[str, Any], int]:
    """Validate and replay a saved JSON macro file via the batch engine."""
    resolved = path.expanduser().resolve()
    if not resolved.exists() or not resolved.is_file():
        raise ValidationError("file_not_found", f"Macro file not found: {resolved}")
    raw = resolved.read_text(encoding="utf-8")
    steps = parse_batch_document(raw)
    if dry_run:
        return (
            {
                "dry_run": True,
                "path": str(resolved),
                "step_count": len(steps),
                "steps": steps,
            },
            0,
        )
    if driver is None:
        raise PhontrolError("missing_driver", "Device driver is required when running a macro.")
    report, exit_code = execute_batch(driver, steps, continue_on_error=continue_on_error)
    report["path"] = str(resolved)
    return report, exit_code
