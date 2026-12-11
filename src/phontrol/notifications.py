from __future__ import annotations

import re
import time
from dataclasses import dataclass
from typing import Any

from phontrol.adb import AdbClient, validate_package_name
from phontrol.errors import PhontrolError, ValidationError, WaitTimeoutError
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


OTP_KEYWORD_RE = re.compile(
    r"\b(?:otp|code|verif(?:y|ication)|passcode|pin|security|confirm(?:ation)?|"
    r"login|log\s*in|sign[\s-]*in|one[\s-]*time|2fa|auth(?:entication)?|token)\b",
    re.IGNORECASE,
)
OTP_NON_CODE_PREFIX_RE = re.compile(
    r"(?:\b(?:ending(?:\s+in)?|card|acct|account|order|ref(?:erence)?|invoice|last|ticket|case|id)\s*(?:#|no\.?)?\s*$)",
    re.IGNORECASE,
)
OTP_PREFIXED_RE = re.compile(r"\b[A-Z]{1,2}-(\d{4,10})\b")
OTP_SPLIT_RE = re.compile(r"(?<![A-Za-z0-9+$:#-])(\d{3})[\s-](\d{3})(?![A-Za-z0-9:-])")
OTP_PLAIN_RE = re.compile(r"(?<![A-Za-z0-9+$:#-])(\d{4,10})(?![A-Za-z0-9:-])")
PHONE_OR_DATE_NOISE_RE = re.compile(r"(?:\+\d{1,3}[\s-]?\d{3}[\s-]?\d{3}|\b\d{3}-\d{3}-\d{4}\b|\b\d{4}-\d{2}-\d{2}\b)")


def _item_signature(item: NotificationItem) -> tuple[str, int, int, str, str]:
    return (item.package, item.user, item.notification_id, item.title, item.text)


def extract_otp_from_text(text: str, min_digits: int = 4, max_digits: int = 8) -> tuple[str, str] | None:
    """Extract `(digits, raw_match)` from notification text, rejecting years/timestamps/phones."""
    if not text.strip():
        return None
    sanitized = PHONE_OR_DATE_NOISE_RE.sub(" ", text)
    has_keyword = bool(OTP_KEYWORD_RE.search(sanitized))

    # 1. Explicit prefixed codes like G-123456.
    for m in OTP_PREFIXED_RE.finditer(sanitized):
        digits = m.group(1)
        if min_digits <= len(digits) <= max_digits:
            return digits, m.group(0)

    # 2. Split 6-digit codes like 123-456 or 123 456 (prefer near keyword, or standalone).
    if min_digits <= 6 <= max_digits:
        for m in OTP_SPLIT_RE.finditer(sanitized):
            digits = m.group(1) + m.group(2)
            window = sanitized[max(0, m.start() - 48) : min(len(sanitized), m.end() + 48)]
            if has_keyword and OTP_KEYWORD_RE.search(window):
                return digits, m.group(0)
        if has_keyword:
            m_first = OTP_SPLIT_RE.search(sanitized)
            if m_first:
                return m_first.group(1) + m_first.group(2), m_first.group(0)

    # 3. Plain 4..10 digit tokens, scoring by proximity/direction to OTP keywords and rejecting non-code prefixes.
    kw_spans = [(km.start(), km.end()) for km in OTP_KEYWORD_RE.finditer(sanitized)]
    candidates: list[tuple[int, int, str, str]] = []
    for m in OTP_PLAIN_RE.finditer(sanitized):
        digits = m.group(1)
        if not (min_digits <= len(digits) <= max_digits):
            continue
        start, end = m.start(), m.end()
        before_prefix = sanitized[max(0, start - 28) : start]
        if OTP_NON_CODE_PREFIX_RE.search(before_prefix):
            continue

        best_dist = 10_000
        follows_kw = False
        for ks, ke in kw_spans:
            if ke <= start:
                dist = start - ke
                if dist <= 32:
                    if not follows_kw or dist < best_dist:
                        best_dist = dist
                    follows_kw = True
            elif ks >= end:
                dist = ks - end
                if dist <= 32 and not follows_kw and dist < best_dist:
                    best_dist = dist
        near_kw = best_dist <= 32

        if not near_kw and len(digits) == 4 and 1990 <= int(digits) <= 2099:
            continue
        if not near_kw and not has_keyword and len(digits) < 6 and len(sanitized.strip()) > 24:
            # Without any OTP keyword in the message, require 6-digit standalone or very short message.
            continue
        tier = 3 if follows_kw else (2 if near_kw else (1 if has_keyword else 0))
        candidates.append((tier, -best_dist, digits, m.group(0)))

    if not candidates:
        return None
    candidates.sort(key=lambda item: (item[0], item[1]), reverse=True)
    _, _, digits, raw_match = candidates[0]
    return digits, raw_match


def extract_otp_from_items(
    items: list[NotificationItem],
    sender_filter: str | None = None,
    min_digits: int = 4,
    max_digits: int = 8,
    ignore_signatures: set[tuple[str, int, int, str, str]] | None = None,
) -> dict[str, Any] | None:
    """Find the first matching OTP across `items`, optionally filtering by package/sender."""
    needle = sender_filter.strip().lower() if sender_filter else None
    for item in items:
        if ignore_signatures is not None and _item_signature(item) in ignore_signatures:
            continue
        if needle:
            hay = f"{item.package} {item.title} {item.subtext}".lower()
            if needle not in hay:
                continue
        combined = " ".join(part for part in (item.title, item.text, item.subtext) if part)
        found = extract_otp_from_text(combined, min_digits=min_digits, max_digits=max_digits)
        if found is not None:
            code, raw_match = found
            return {
                "code": code,
                "raw_match": raw_match,
                "package": item.package,
                "title": item.title,
                "text": item.text,
                "id": item.notification_id,
            }
    return None


def wait_for_otp(
    adb: AdbClient,
    serial: str,
    sender_filter: str | None = None,
    pkg_filter: str | None = None,
    timeout: float = 30.0,
    interval: float = 1.0,
    since_now: bool = False,
    min_digits: int = 4,
    max_digits: int = 8,
) -> dict[str, Any]:
    """Scan or poll active notifications for a verification/OTP code."""
    if not (4 <= min_digits <= max_digits <= 10):
        raise ValidationError("invalid_digits", "OTP digit bounds must satisfy 4 <= min_digits <= max_digits <= 10.")
    if timeout < 0:
        raise ValidationError("invalid_timeout", "--timeout must be >= 0.")
    if interval <= 0:
        raise ValidationError("invalid_interval", "--interval must be > 0.")
    if pkg_filter:
        validate_package_name(pkg_filter)

    started = time.monotonic()
    deadline = started + timeout

    def _poll_items(call_timeout: float) -> list[NotificationItem]:
        data = fetch_notifications(
            adb=adb,
            serial=serial,
            max_items=MAX_NOTIFICATIONS_CAP,
            pkg_filter=pkg_filter,
            redact=False,
            timeout=max(2.0, min(call_timeout, 12.0)),
        )
        return [
            NotificationItem(
                package=str(n["package"]),
                user=int(n["user"]),
                notification_id=int(n["id"]),
                title=str(n["title"]),
                text=str(n["text"]),
                subtext=str(n["subtext"]),
            )
            for n in data["notifications"]
        ]

    ignore_sigs: set[tuple[str, int, int, str, str]] | None = None
    if since_now:
        baseline = _poll_items(min(timeout or 10.0, 10.0))
        ignore_sigs = {_item_signature(item) for item in baseline}

    while True:
        remaining = deadline - time.monotonic()
        items = _poll_items(remaining if remaining > 0 else 5.0)
        match = extract_otp_from_items(
            items,
            sender_filter=sender_filter,
            min_digits=min_digits,
            max_digits=max_digits,
            ignore_signatures=ignore_sigs,
        )
        if match is not None:
            match["elapsed_sec"] = round(time.monotonic() - started, 2)
            match["since_now"] = since_now
            return match

        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise WaitTimeoutError(
                f"No OTP notification matched within {time.monotonic() - started:.1f}s.",
                last_state={"checked_notifications": len(items), "sender_filter": sender_filter},
            )
        time.sleep(min(interval, remaining))
