from __future__ import annotations

import mimetypes
from pathlib import Path
from typing import Any

from phontrol.adb import AdbClient, quote_shell_args, validate_package_name
from phontrol.errors import PhontrolError, ValidationError
from phontrol.media import push_media


def share_content(
    adb: AdbClient,
    serial: str,
    file_path: Path | None = None,
    text: str | None = None,
    to_pkg: str | None = None,
    mime: str | None = None,
    remote_path: str | None = None,
    overwrite: bool = True,
    index_timeout: float = 6.0,
    timeout: float = 15.0,
) -> dict[str, Any]:
    """Share a local media file and/or text to an Android app via ACTION_SEND.

    When `file_path` is provided, pushes it via MediaStore (`push_media(..., gallery=True)`)
    so the intent uses a `content://media/...` URI instead of `file://` (avoiding Android 7+
    FileUriExposedException).
    """
    if file_path is None and (text is None or text == ""):
        raise ValidationError("missing_share_content", "Provide a file path and/or --text to share.")
    if to_pkg is not None:
        validate_package_name(to_pkg)
    if mime is not None and any(ch in mime for ch in ("\x00", "\r", "\n")):
        raise ValidationError("invalid_mime", f"Invalid MIME type: {mime!r}")

    pushed: dict[str, object] | None = None
    media_uri: str | None = None
    resolved_mime = mime

    if file_path is not None:
        pushed = push_media(
            adb=adb,
            serial=serial,
            local_path=file_path,
            remote_path=remote_path,
            gallery=True,
            overwrite=overwrite,
            index_timeout=index_timeout,
        )
        media_uri = str(pushed["media_uri"])
        if not resolved_mime:
            guessed, _ = mimetypes.guess_type(file_path.name)
            resolved_mime = str(pushed.get("mime") or guessed or "*/*")
    else:
        resolved_mime = resolved_mime or "text/plain"

    args = [
        "am",
        "start",
        "-a",
        "android.intent.action.SEND",
        "-t",
        resolved_mime,
    ]
    if media_uri is not None:
        args.extend(["--eu", "android.intent.extra.STREAM", media_uri, "--grant-read-uri-permission"])
    if text is not None and text != "":
        args.extend(["--es", "android.intent.extra.TEXT", text])
    if to_pkg is not None:
        args.extend(["-p", to_pkg])

    proc = adb.shell_raw(serial, quote_shell_args(args), timeout=timeout, check=False)
    combined = "\n".join(part for part in (proc.stdout.strip(), proc.stderr.strip()) if part)
    low = combined.lower()
    if proc.returncode != 0 or "error:" in low or "exception" in low or "unable to resolve" in low:
        raise PhontrolError("share_failed", f"ACTION_SEND intent failed: {combined or f'exit {proc.returncode}'}")

    return {
        "shared": True,
        "to_package": to_pkg,
        "mime": resolved_mime,
        "media_uri": media_uri,
        "remote_path": str(pushed["remote_path"]) if pushed else None,
        "text_chars": len(text) if text else 0,
        "output": combined,
    }
