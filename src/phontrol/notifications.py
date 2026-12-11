from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Any

from phontrol.adb import AdbClient, validate_package_name
from phontrol.errors import PhontrolError, ValidationError
from phontrol.screen import MAX_LABEL_LEN

RECORD_RE = re.compile(
    r"NotificationRecord\([^:]+:\s*pkg=(?P<pkg>[^\s]+)\s+"
    r"user=UserHandle\{(?P<user>-?\d+)\}\s+id=(?P<id>-?\d+)"
)
EXTRA_RE = re.compile(
    r"^\s*android\.(?P<field>title|text|subText|bigText)="
    r"(?:String|SpannableString|CharSequence)?\s*\((?P<val>.*)\)\s*$"
)
SECTION_STOP_PREFIXES = (
    "Enqueued Notification List",
    "Historical Notifications",
    "Snoozed notifications",
    "RankingHelper",
    "Archive",
    "NotificationHistory",
)
MAX_NOTIFICATIONS_CAP = 100


@dataclass(frozen=True)
class NotificationItem:
    package: str
    user: int
    notification_id: int
    title: str = ""
    text: str = ""
    subtext: str = ""

    def to_dict(self) -> dict[str, object]:
        return {
            "package": self.package,
            "user": self.user,
            "id": self.notification_id,
            "title": self.title,
            "text": self.text,
            "subtext": self.subtext,
        }


def _clean_field(raw: str) -> str:
    collapsed = re.sub(r"[\r\n\t]+", " ", raw)
    cleaned = "".join(ch for ch in collapsed if ch >= " ").strip()
    if len(cleaned) > MAX_LABEL_LEN:
        return cleaned[: MAX_LABEL_LEN - 1] + "…"
    return cleaned


def parse_notifications_dumpsys(
    raw: str,
    pkg_filter: str | None = None,
    max_items: int = 30,
) -> tuple[list[NotificationItem], bool]:
    """Parse active NotificationRecord entries from `dumpsys notification` output."""
    if not raw.strip():
        raise PhontrolError("notifications_unavailable", "dumpsys notification returned empty output.")
    lower_head = raw[:400].lower()
    if "permission denial" in lower_head or "can't find service: notification" in lower_head:
        raise PhontrolError("notifications_unavailable", raw.splitlines()[0].strip())

    records: list[NotificationItem] = []
    cur_pkg: str | None = None
    cur_user = 0
    cur_id = 0
    fields: dict[str, str] = {}

    def flush() -> None:
        nonlocal cur_pkg, fields
        if cur_pkg is None:
            return
        if pkg_filter is None or cur_pkg == pkg_filter:
            title = fields.get("title", "")
            text = fields.get("bigText") or fields.get("text", "")
            subtext = fields.get("subText", "")
            records.append(
                NotificationItem(
                    package=cur_pkg,
                    user=cur_user,
                    notification_id=cur_id,
                    title=title,
                    text=text,
                    subtext=subtext,
                )
            )
        cur_pkg = None
        fields = {}

    for line in raw.splitlines():
        stripped = line.strip()
        if any(stripped.startswith(prefix) for prefix in SECTION_STOP_PREFIXES):
            flush()
            break

        m_rec = RECORD_RE.search(line)
        if m_rec:
            flush()
            cur_pkg = m_rec.group("pkg")
            cur_user = int(m_rec.group("user"))
            cur_id = int(m_rec.group("id"))
            fields = {}
            continue

        if cur_pkg is not None:
            m_ext = EXTRA_RE.match(line)
            if m_ext:
                field_name = m_ext.group("field")
                val = _clean_field(m_ext.group("val"))
                if val and val.lower() != "null":
                    fields[field_name] = val

    flush()
    truncated = len(records) > max_items
    if truncated:
        records = records[:max_items]
    return records, truncated


def fetch_notifications(
    adb: AdbClient,
    serial: str,
    max_items: int = 30,
    pkg_filter: str | None = None,
    redact: bool = False,
    timeout: float = 12.0,
) -> dict[str, Any]:
    if not (1 <= max_items <= MAX_NOTIFICATIONS_CAP):
        raise ValidationError(
            "invalid_max",
            f"--max must be between 1 and {MAX_NOTIFICATIONS_CAP}.",
        )
    if pkg_filter:
        validate_package_name(pkg_filter)

    args = ["dumpsys", "notification"] if redact else ["dumpsys", "notification", "--noredact"]
    proc = adb.run(
        ["shell", " ".join(args)],
        serial=serial,
        timeout=timeout,
        check=False,
    )
    raw = proc.stdout
    if (proc.returncode != 0 or "Unknown option" in raw or not raw.strip()) and not redact:
        proc = adb.run(["shell", "dumpsys notification"], serial=serial, timeout=timeout, check=False)
        raw = proc.stdout
    if proc.returncode != 0:
        raise PhontrolError(
            "notifications_unavailable",
            proc.stderr.strip() or raw.strip() or f"dumpsys notification exited {proc.returncode}",
        )

    items, truncated = parse_notifications_dumpsys(raw, pkg_filter=pkg_filter, max_items=max_items)
    return {
        "count": len(items),
        "truncated": truncated,
        "redacted": redact,
        "package_filter": pkg_filter,
        "notifications": [item.to_dict() for item in items],
    }
