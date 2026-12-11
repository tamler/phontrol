from __future__ import annotations

import time
from typing import TYPE_CHECKING, Any

from phontrol.errors import ValidationError
from phontrol.screen import Element

if TYPE_CHECKING:
    from phontrol.driver import PhoneDriver

PERMISSION_PACKAGES = frozenset(
    {
        "com.android.permissioncontroller",
        "com.google.android.permissioncontroller",
        "com.android.packageinstaller",
        "com.google.android.packageinstaller",
        "com.samsung.android.permissioncontroller",
        "com.miui.securitycenter",
    }
)

ALLOW_RESOURCE_IDS = (
    "permission_allow_foreground_only_button",
    "permission_allow_button",
    "permission_allow_one_time_button",
    "permission_allow_all_button",
)

DENY_RESOURCE_IDS = (
    "permission_deny_button",
    "permission_deny_and_dont_ask_again_button",
)

ALLOW_LABELS = (
    "while using the app",
    "only this time",
    "allow all",
    "allow",
)

DENY_LABELS = (
    "don't allow",
    "dont allow",
    "deny",
    "deny & don't ask again",
)

STRONG_DISMISS_LABELS = (
    "not now",
    "maybe later",
    "no thanks",
    "no, thanks",
    "remind me later",
    "got it",
)

MODAL_ONLY_DISMISS_LABELS = (
    "skip",
    "dismiss",
    "close",
    "later",
)

MODAL_WINDOW_HINTS = ("dialog", "popup", "alert", "chooser", "sheet", "modal", "prompt")
MODAL_RESOURCE_HINTS = (
    "alerttitle",
    "buttonpanel",
    "android:id/button1",
    "android:id/button2",
    "dialog",
    "bottom_sheet",
)

FORBIDDEN_TOKENS = (
    "delete",
    "uninstall",
    "remove",
    "erase",
    "format",
    "factory reset",
    "purchase",
    "buy",
    "subscribe",
    "pay ",
    "log out",
    "logout",
    "sign out",
    "deactivate",
)

VALID_POLICIES = frozenset({"allow", "deny", "dismiss"})
MAX_DIALOGS_CAP = 10


def _is_forbidden(label_lower: str) -> bool:
    return any(tok in label_lower for tok in FORBIDDEN_TOKENS)


def _is_clickable_candidate(elem: Element) -> bool:
    if elem.bounds.empty:
        return False
    if "clickable" not in elem.states and elem.role != "button":
        return False
    return "disabled" not in elem.states


def _is_modal_context(focus_window: str, elements: list[Element]) -> bool:
    fw_low = focus_window.lower()
    if any(hint in fw_low for hint in MODAL_WINDOW_HINTS):
        return True
    for elem in elements:
        rid_low = elem.resource_id.lower()
        if any(hint in rid_low for hint in MODAL_RESOURCE_HINTS):
            return True
    return len(elements) <= 8


def find_popup_action(
    app_pkg: str,
    elements: list[Element],
    policy: str = "allow",
    focus_window: str = "",
) -> tuple[Element, str] | None:
    """Select a single safe popup/permission button to tap, or None if no popup matches."""
    if policy not in VALID_POLICIES:
        raise ValidationError("invalid_policy", f"Invalid popup policy {policy!r}; expected allow, deny, or dismiss.")

    candidates = [e for e in elements if _is_clickable_candidate(e)]
    if not candidates:
        return None

    in_permission_pkg = app_pkg in PERMISSION_PACKAGES
    has_permission_res_id = any(
        any(rid in e.resource_id for rid in (*ALLOW_RESOURCE_IDS, *DENY_RESOURCE_IDS)) for e in candidates
    )
    is_permission_dialog = in_permission_pkg or has_permission_res_id

    if is_permission_dialog and policy in ("allow", "deny"):
        target_ids = ALLOW_RESOURCE_IDS if policy == "allow" else DENY_RESOURCE_IDS
        for rid in target_ids:
            for elem in candidates:
                if elem.resource_id.endswith(rid) or f"/{rid}" in elem.resource_id:
                    lbl = elem.label.strip().lower()
                    if not _is_forbidden(lbl):
                        return elem, f"permission_id:{rid}"

        target_labels = ALLOW_LABELS if policy == "allow" else DENY_LABELS
        for wanted in target_labels:
            for elem in candidates:
                lbl = elem.label.strip().lower()
                if lbl == wanted and not _is_forbidden(lbl):
                    return elem, f"permission_label:{wanted}"

    # Safe nag/modal dismissal: unambiguous nag labels work broadly; generic labels require modal context.
    modal_ctx = is_permission_dialog or _is_modal_context(focus_window, elements)
    allowed_labels = (*STRONG_DISMISS_LABELS, *MODAL_ONLY_DISMISS_LABELS) if modal_ctx else STRONG_DISMISS_LABELS
    for wanted in allowed_labels:
        for elem in candidates:
            lbl = elem.label.strip().lower()
            if lbl == wanted and not _is_forbidden(lbl):
                return elem, f"dismiss_label:{wanted}"

    return None


def dismiss_popups(
    driver: PhoneDriver,
    policy: str = "allow",
    max_dialogs: int = 3,
    dry_run: bool = False,
    settle_sec: float = 0.45,
) -> dict[str, Any]:
    """Detect and safely dismiss up to `max_dialogs` chained Android permission/modal popups."""
    if policy not in VALID_POLICIES:
        raise ValidationError("invalid_policy", f"Invalid popup policy {policy!r}; expected allow, deny, or dismiss.")
    if not (1 <= max_dialogs <= MAX_DIALOGS_CAP):
        raise ValidationError("invalid_max", f"--max must be between 1 and {MAX_DIALOGS_CAP}.")

    actions: list[dict[str, Any]] = []
    for _ in range(max_dialogs):
        snap, _, _ = driver._capture_snapshot_once(ocr_mode="off")
        match = find_popup_action(snap.app_pkg, snap.elements, policy=policy, focus_window=snap.focus_window)
        if match is None:
            break
        elem, reason = match
        cx, cy = elem.bounds.cx, elem.bounds.cy
        action_info: dict[str, Any] = {
            "app_pkg": snap.app_pkg,
            "reason": reason,
            "label": elem.label,
            "resource_id": elem.resource_id,
            "x": cx,
            "y": cy,
            "tapped": not dry_run,
        }
        actions.append(action_info)
        if dry_run:
            break
        driver.adb.shell_args(driver.device.serial, ["input", "tap", str(cx), str(cy)])
        if settle_sec > 0:
            time.sleep(settle_sec)

    return {
        "policy": policy,
        "dry_run": dry_run,
        "dismissed_count": len(actions),
        "actions": actions,
    }
