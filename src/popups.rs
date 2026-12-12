use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};
use crate::screen::Element;

pub const MAX_DIALOGS_CAP: usize = 10;

const PERMISSION_PACKAGES: &[&str] = &[
    "com.android.permissioncontroller",
    "com.google.android.permissioncontroller",
    "com.android.packageinstaller",
    "com.google.android.packageinstaller",
    "com.samsung.android.permissioncontroller",
    "com.miui.securitycenter",
];

const ALLOW_RESOURCE_IDS: &[&str] = &[
    "permission_allow_foreground_only_button",
    "permission_allow_button",
    "permission_allow_one_time_button",
    "permission_allow_all_button",
];

const DENY_RESOURCE_IDS: &[&str] = &[
    "permission_deny_button",
    "permission_deny_and_dont_ask_again_button",
];

const ALLOW_LABELS: &[&str] = &[
    "while using the app",
    "only this time",
    "allow all",
    "allow",
];
const DENY_LABELS: &[&str] = &[
    "don't allow",
    "dont allow",
    "deny",
    "deny & don't ask again",
];
const STRONG_DISMISS_LABELS: &[&str] = &[
    "not now",
    "maybe later",
    "no thanks",
    "no, thanks",
    "remind me later",
    "got it",
];
const MODAL_ONLY_DISMISS_LABELS: &[&str] = &["skip", "dismiss", "close", "later"];
const MODAL_WINDOW_HINTS: &[&str] = &[
    "dialog", "popup", "alert", "chooser", "sheet", "modal", "prompt",
];
const MODAL_RESOURCE_HINTS: &[&str] = &[
    "alerttitle",
    "buttonpanel",
    "android:id/button1",
    "android:id/button2",
    "dialog",
    "bottom_sheet",
];
const FORBIDDEN_TOKENS: &[&str] = &[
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
];

fn is_forbidden(label_low: &str) -> bool {
    FORBIDDEN_TOKENS.iter().any(|tok| label_low.contains(tok))
}

fn is_clickable_candidate(elem: &Element) -> bool {
    if elem.bounds.empty() {
        return false;
    }
    let clickable = elem.states.iter().any(|s| s == "clickable") || elem.role == "button";
    let disabled = elem.states.iter().any(|s| s == "disabled");
    clickable && !disabled
}

fn is_modal_context(focus_window: &str, elements: &[Element]) -> bool {
    let fw_low = focus_window.to_lowercase();
    if MODAL_WINDOW_HINTS.iter().any(|h| fw_low.contains(h)) {
        return true;
    }
    for elem in elements {
        let rid_low = elem.resource_id.to_lowercase();
        if MODAL_RESOURCE_HINTS.iter().any(|h| rid_low.contains(h)) {
            return true;
        }
    }
    elements.len() <= 8
}

pub fn find_popup_action<'a>(
    app_pkg: &str,
    elements: &'a [Element],
    policy: &str,
    focus_window: &str,
) -> Result<Option<(&'a Element, String)>> {
    if !matches!(policy, "allow" | "deny" | "dismiss") {
        return Err(PhontrolError::validation(
            "invalid_policy",
            format!("Invalid popup policy {policy:?}; expected allow, deny, or dismiss."),
        ));
    }

    let candidates: Vec<&Element> = elements
        .iter()
        .filter(|e| is_clickable_candidate(e))
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }

    // Require the foreground package itself to be an Android permission controller
    // so an app-owned button cannot spoof a permission resource-id substring.
    let is_perm_dialog = PERMISSION_PACKAGES.contains(&app_pkg);

    if is_perm_dialog && matches!(policy, "allow" | "deny") {
        let target_ids = if policy == "allow" {
            ALLOW_RESOURCE_IDS
        } else {
            DENY_RESOURCE_IDS
        };
        for rid in target_ids {
            for elem in &candidates {
                if elem.resource_id.ends_with(rid) || elem.resource_id.contains(&format!("/{rid}"))
                {
                    let lbl = elem.label.trim().to_lowercase();
                    if !is_forbidden(&lbl) {
                        return Ok(Some((elem, format!("permission_id:{rid}"))));
                    }
                }
            }
        }
        let target_labels = if policy == "allow" {
            ALLOW_LABELS
        } else {
            DENY_LABELS
        };
        for wanted in target_labels {
            for elem in &candidates {
                let lbl = elem.label.trim().to_lowercase();
                if lbl == *wanted && !is_forbidden(&lbl) {
                    return Ok(Some((elem, format!("permission_label:{wanted}"))));
                }
            }
        }
    }

    let modal_ctx = is_perm_dialog || is_modal_context(focus_window, elements);
    let mut allowed: Vec<&str> = STRONG_DISMISS_LABELS.to_vec();
    if modal_ctx {
        allowed.extend_from_slice(MODAL_ONLY_DISMISS_LABELS);
    }
    for wanted in allowed {
        for elem in &candidates {
            let lbl = elem.label.trim().to_lowercase();
            if lbl == wanted && !is_forbidden(&lbl) {
                return Ok(Some((elem, format!("dismiss_label:{wanted}"))));
            }
        }
    }

    Ok(None)
}

pub fn dismiss_popups(
    driver: &PhoneDriver<'_>,
    policy: &str,
    max_dialogs: usize,
    dry_run: bool,
    settle_sec: f64,
) -> Result<Value> {
    if !matches!(policy, "allow" | "deny" | "dismiss") {
        return Err(PhontrolError::validation(
            "invalid_policy",
            format!("Invalid popup policy {policy:?}; expected allow, deny, or dismiss."),
        ));
    }
    if !(1..=MAX_DIALOGS_CAP).contains(&max_dialogs) {
        return Err(PhontrolError::validation(
            "invalid_max",
            format!("--max must be between 1 and {MAX_DIALOGS_CAP}."),
        ));
    }

    let mut actions = Vec::new();
    for _ in 0..max_dialogs {
        let (mut snap, _, _) = driver.capture_snapshot_once("off", 10.0)?;
        if snap.capture_uncertain {
            thread::sleep(Duration::from_millis(120));
            snap = driver.capture_snapshot_once("off", 10.0)?.0;
        }
        if snap.capture_uncertain {
            return Err(PhontrolError::new(
                "capture_uncertain",
                "Screen changed mid-capture across two attempts; refusing to tap stale popup coordinates.",
            ));
        }
        let Some((elem, reason)) =
            find_popup_action(&snap.app_pkg, &snap.elements, policy, &snap.focus_window)?
        else {
            break;
        };
        let (cx, cy) = (elem.bounds.cx(), elem.bounds.cy());
        actions.push(json!({
            "app_pkg": snap.app_pkg,
            "reason": reason,
            "label": elem.label,
            "resource_id": elem.resource_id,
            "x": cx,
            "y": cy,
            "tapped": !dry_run,
        }));
        if dry_run {
            break;
        }
        let (xs, ys) = (cx.to_string(), cy.to_string());
        driver.adb.shell_args(
            &driver.device.serial,
            &["input", "tap", &xs, &ys],
            10.0,
            true,
        )?;
        if settle_sec > 0.0 {
            thread::sleep(Duration::from_secs_f64(settle_sec));
        }
    }

    Ok(json!({
        "policy": policy,
        "dry_run": dry_run,
        "dismissed_count": actions.len(),
        "actions": actions,
    }))
}
