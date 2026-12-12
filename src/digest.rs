use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::adb::{AdbClient, validate_package_name};
use crate::comms::{call_status, sms_list_since};
use crate::conditions::{battery_status, net_status};
use crate::errors::{PhontrolError, Result};
use crate::notifications::{RawNotificationItem, fetch_raw_notifications};
use crate::state::{DeviceStateStore, unix_secs_f64, validate_cursor_name};

const MAX_CURSOR_FINGERPRINTS: usize = 500;
const LOW_BATTERY_THRESHOLD_PCT: i64 = 15;
const HIGH_TEMP_THRESHOLD_C: f64 = 42.0;

#[derive(Debug, Clone)]
pub struct DigestOptions {
    pub since_last: bool,
    pub cursor: String,
    pub peek: bool,
    pub reset: bool,
    pub pkg_filters: Vec<String>,
    pub redact: bool,
    pub max_items: usize,
    pub include_sms: bool,
}

impl Default for DigestOptions {
    fn default() -> Self {
        Self {
            since_last: false,
            cursor: "default".to_string(),
            peek: false,
            reset: false,
            pkg_filters: Vec::new(),
            redact: false,
            max_items: 50,
            include_sms: true,
        }
    }
}

pub fn parse_pkg_filters(csv: Option<&str>) -> Result<Vec<String>> {
    let Some(raw) = csv else {
        return Ok(Vec::new());
    };
    let mut pkgs = Vec::new();
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        validate_package_name(p)?;
        if !pkgs.iter().any(|existing| existing == p) {
            pkgs.push(p.to_string());
        }
    }
    if pkgs.is_empty() {
        return Err(PhontrolError::validation(
            "invalid_pkg_filter",
            "`--pkg` was provided without any valid package name.",
        ));
    }
    Ok(pkgs)
}

pub fn validate_digest_options(opts: &DigestOptions) -> Result<()> {
    if opts.reset && opts.peek {
        return Err(PhontrolError::validation(
            "conflicting_flags",
            "Cannot combine `--reset` with `--peek`; peek must never modify or clear cursor state.",
        ));
    }
    if !(1..=100).contains(&opts.max_items) {
        return Err(PhontrolError::validation(
            "invalid_max_items",
            "--max-items must be in 1..=100.",
        ));
    }
    for p in &opts.pkg_filters {
        validate_package_name(p)?;
    }
    validate_cursor_name(&opts.cursor)?;
    Ok(())
}

fn raw_notification_fingerprint(item: &RawNotificationItem) -> String {
    let mut h = Sha256::new();
    for part in [
        item.package.as_str(),
        &item.user.to_string(),
        &item.id.to_string(),
        item.tag.as_str(),
        item.raw_title.as_str(),
        item.raw_text.as_str(),
        item.raw_subtext.as_str(),
    ] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    format!("{:x}", h.finalize())
}

struct CollectedDigest {
    payload: Value,
    pending_cursor: Option<Value>,
}

fn load_health_probes(cursor: Option<&Value>) -> BTreeMap<String, Option<String>> {
    let mut map = BTreeMap::new();
    if let Some(obj) = cursor
        .and_then(|c| c.get("health_probes"))
        .and_then(Value::as_object)
    {
        for (k, v) in obj {
            map.insert(k.clone(), v.as_str().map(ToString::to_string));
        }
    } else if let Some(arr) = cursor
        .and_then(|c| c.get("last_health_alerts"))
        .and_then(Value::as_array)
    {
        // Legacy fallback migration from flat alert array.
        for a in arr.iter().filter_map(Value::as_str) {
            if a.starts_with("low_battery:") {
                map.insert("battery".into(), Some(a.to_string()));
            } else if a.starts_with("high_temp:") {
                map.insert("temp".into(), Some(a.to_string()));
            } else if a == "network_offline" {
                map.insert("network".into(), Some(a.to_string()));
            } else if a == "call_ringing" {
                map.insert("call".into(), Some(a.to_string()));
            } else if a == "screen_locked" {
                map.insert("screen".into(), Some(a.to_string()));
            }
        }
    }
    map
}

fn load_sms_watermarks(cursor: Option<&Value>) -> BTreeMap<String, i64> {
    let mut map = BTreeMap::new();
    if let Some(obj) = cursor
        .and_then(|c| c.get("sms_watermarks"))
        .and_then(Value::as_object)
    {
        for (k, v) in obj {
            if let Some(id) = v.as_i64() {
                map.insert(k.clone(), id);
            }
        }
    } else if let Some(legacy_id) = cursor
        .and_then(|c| c.get("last_sms_id"))
        .and_then(Value::as_i64)
    {
        map.insert("0".to_string(), legacy_id);
    }
    map
}

fn collect_digest_unlocked(
    adb: &dyn AdbClient,
    serial: &str,
    store: &DeviceStateStore,
    opts: &DigestOptions,
) -> Result<CollectedDigest> {
    // Load existing cursor unless --reset was requested (staged: never delete before probes succeed).
    // Even when since_last=false, load existing cursor when !reset so we can preserve other probes'
    // state and still fail closed on corrupt cursor files.
    let existing_cursor = if opts.reset {
        None
    } else {
        store.load_digest(&opts.cursor)?
    };
    let prev_cursor = if opts.since_last && !opts.reset {
        existing_cursor.as_ref()
    } else {
        None
    };

    let prev_seen_vec: Vec<String> = existing_cursor
        .as_ref()
        .and_then(|c| c.get("seen_notifications").and_then(Value::as_array))
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let prev_seen_set: HashSet<&str> = if opts.since_last && !opts.reset {
        prev_seen_vec.iter().map(String::as_str).collect()
    } else {
        HashSet::new()
    };

    let mut sms_watermarks = load_sms_watermarks(existing_cursor.as_ref());
    let prev_health_probes = load_health_probes(existing_cursor.as_ref());
    let prev_health_alerts: HashSet<String> = if prev_cursor.is_some() {
        prev_health_probes.values().flatten().cloned().collect()
    } else {
        HashSet::new()
    };

    let mut degraded: Vec<String> = Vec::new();

    // 1. Notifications (package-filtered BEFORE truncation, fingerprinted on full raw fields).
    let raw_notifs = fetch_raw_notifications(adb, serial, &opts.pkg_filters, 10.0);
    let (notif_available, notif_error, all_notifs) = match raw_notifs {
        Ok(v) => (true, None, v),
        Err(e) => {
            degraded.push("notifications_unavailable".to_string());
            let err_msg = if opts.redact {
                "notifications probe failed".to_string()
            } else {
                e.message
            };
            (false, Some(err_msg), Vec::new())
        }
    };

    let mut active_fp_set: HashSet<String> = HashSet::new();
    let mut delivered_fps: Vec<String> = Vec::new();
    let mut filtered_notifs: Vec<Value> = Vec::new();
    let mut unseen_notif_total = 0usize;
    for item in &all_notifs {
        let fp = raw_notification_fingerprint(item);
        active_fp_set.insert(fp.clone());
        if opts.since_last && prev_seen_set.contains(fp.as_str()) {
            continue;
        }
        unseen_notif_total += 1;
        if filtered_notifs.len() < opts.max_items {
            delivered_fps.push(fp);
            let mut out_title = item.title.clone();
            let mut out_text = item.text.clone();
            let mut out_subtext = item.subtext.clone();
            if opts.redact {
                if !out_title.is_empty() {
                    out_title = format!("<redacted {} chars>", item.raw_title.chars().count());
                }
                if !out_text.is_empty() {
                    out_text = format!("<redacted {} chars>", item.raw_text.chars().count());
                }
                if !out_subtext.is_empty() {
                    out_subtext = format!("<redacted {} chars>", item.raw_subtext.chars().count());
                }
            }
            filtered_notifs.push(json!({
                "package": item.package,
                "user": item.user,
                "id": item.id,
                "title": out_title,
                "text": out_text,
                "subtext": out_subtext,
            }));
        }
    }
    let notifications_more_pending = unseen_notif_total > filtered_notifs.len();

    let mut by_app: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for n in &filtered_notifs {
        let pkg = n["package"].as_str().unwrap_or("unknown").to_string();
        by_app.entry(pkg).or_default().push(json!({
            "title": n["title"],
            "text": n["text"],
            "subtext": n["subtext"],
        }));
    }

    // 2. SMS inbox: ascending ID pagination, per-Android-user watermark advanced ONLY to delivered ID.
    let (sms_available, sms_error, sms_user_id, filtered_sms, sms_more_pending, delivered_max_sms) =
        if opts.include_sms {
            // Query with the previous watermark only after resolving user inside sms_list_since?
            // If we have a watermark for user 0 and current user differs, querying without where
            // when multiple users exist could be needed; pass None on first check if unknown, OR
            // check sms_watermarks safely: sms_list_since resolves current user first; let's pass
            // the watermark only when exactly one user matches or query with `None` if no watermark.
            // To be 100% accurate across multi-user switches, resolve watermark after user_id is known
            // by passing `None` when >1 watermarks exist or passing the single watermark? Better:
            // query with `None` only if current user isn't known, wait — we can pass `after_id` directly
            // when `opts.since_last` and `sms_watermarks.len() == 1` only if user matches! Actually
            // `sms_list_since` accepts `Option<i64>` after resolving `user_id` — let's pass `None`
            // when `sms_watermarks` has no entry or let's look up by current user via a tiny closure?
            // Even cleaner: `sms_list_since` returns `user_id` AND sorts ascending. If we first query
            // with `after_id = None` when `sms_watermarks.is_empty()` or `after_id = sms_watermarks.get(&uid)`!
            let cur_user_str = adb
                .shell_raw(serial, "am get-current-user", 4.0, false)
                .ok()
                .and_then(|o| {
                    if o.returncode == 0 {
                        o.stdout.trim().parse::<u32>().ok().map(|u| u.to_string())
                    } else {
                        None
                    }
                });
            let after_id = if opts.since_last {
                cur_user_str
                    .as_deref()
                    .and_then(|u| sms_watermarks.get(u).copied())
            } else {
                None
            };
            match sms_list_since(adb, serial, after_id, opts.max_items) {
                Ok(v) => {
                    let uid = v["user_id"].as_u64().unwrap_or(0).to_string();
                    let prev_uid_max = if opts.since_last {
                        sms_watermarks.get(&uid).copied()
                    } else {
                        None
                    };
                    let raw_msgs = v
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut unseen: Vec<Value> = raw_msgs
                        .into_iter()
                        .filter(|m| {
                            if let (Some(prev), Some(cur)) =
                                (prev_uid_max, m.get("id").and_then(Value::as_i64))
                            {
                                cur > prev
                            } else {
                                true
                            }
                        })
                        .collect();
                    let mut more = v["more_pending"].as_bool().unwrap_or(false);
                    if unseen.len() > opts.max_items {
                        more = true;
                        unseen.truncate(opts.max_items);
                    }
                    let mut max_deliv = prev_uid_max;
                    let mut out_sms = Vec::with_capacity(unseen.len());
                    for mut m in unseen {
                        if let Some(id) = m.get("id").and_then(Value::as_i64) {
                            max_deliv = Some(max_deliv.map_or(id, |cur| cur.max(id)));
                        }
                        if opts.redact {
                            if let Some(b) = m.get("body").and_then(Value::as_str)
                                && !b.is_empty()
                            {
                                m["body"] =
                                    json!(format!("<redacted {} chars>", b.chars().count()));
                            }
                            if let Some(a) = m.get("address").and_then(Value::as_str)
                                && !a.is_empty()
                            {
                                m["address"] = json!("<redacted>");
                            }
                        }
                        out_sms.push(m);
                    }
                    (true, None, Some(uid), out_sms, more, max_deliv)
                }
                Err(e) => {
                    degraded.push("sms_unavailable".to_string());
                    let err_msg = if opts.redact {
                        "sms probe failed".to_string()
                    } else {
                        e.message
                    };
                    (false, Some(err_msg), None, Vec::new(), false, None)
                }
            }
        } else {
            (false, None, None, Vec::new(), false, None)
        };

    // 3. Health snapshot with per-probe state preservation on partial failure.
    let bat = battery_status(adb, serial, 6.0).ok();
    let net = net_status(adb, serial, 6.0).ok();
    let call = call_status(adb, serial, 6.0).ok();
    let meta = adb.screen_meta(serial, 6.0).ok();

    let any_health_ok = bat.is_some() || net.is_some() || call.is_some() || meta.is_some();
    if !notif_available && !sms_available && !any_health_ok {
        let detail = notif_error
            .or(sms_error)
            .unwrap_or_else(|| "All device digest probes failed.".to_string());
        return Err(PhontrolError::device(
            "digest_probe_failed",
            format!("Unable to query device for digest: {detail}"),
        ));
    }

    let bat_pct = bat.as_ref().and_then(|b| b["level_pct"].as_i64());
    let temp_c = bat.as_ref().and_then(|b| b["temp_c"].as_f64());
    let wifi_on = net.as_ref().and_then(|n| n["wifi_enabled"].as_bool());
    let data_on = net
        .as_ref()
        .and_then(|n| n["mobile_data_enabled"].as_bool());
    let call_state = call
        .as_ref()
        .and_then(|c| c["call_state"].as_str())
        .unwrap_or("unknown")
        .to_string();
    let locked = meta.as_ref().map(|m| m.locked);
    let app_pkg = meta.as_ref().map(|m| m.app_pkg.clone()).unwrap_or_default();

    let mut merged_probes = prev_health_probes.clone();
    let mut current_alerts: Vec<String> = Vec::new();

    if let Some(pct) = bat_pct {
        let alert = (pct <= LOW_BATTERY_THRESHOLD_PCT).then(|| format!("low_battery:{pct}%"));
        merged_probes.insert("battery".into(), alert);
    } else {
        degraded.push("battery_unavailable".to_string());
    }
    if let Some(tc) = temp_c {
        let alert = (tc >= HIGH_TEMP_THRESHOLD_C).then(|| format!("high_temp:{tc:.1}C"));
        merged_probes.insert("temp".into(), alert);
    }
    if net.is_some() {
        let alert = (wifi_on == Some(false) && data_on == Some(false))
            .then(|| "network_offline".to_string());
        merged_probes.insert("network".into(), alert);
    } else {
        degraded.push("network_unavailable".to_string());
    }
    if call.is_some() {
        let alert = (call_state == "ringing").then(|| "call_ringing".to_string());
        merged_probes.insert("call".into(), alert);
    } else {
        degraded.push("call_unavailable".to_string());
    }
    if let Some(is_locked) = locked {
        let alert = is_locked.then(|| "screen_locked".to_string());
        merged_probes.insert("screen".into(), alert);
    } else {
        degraded.push("screen_unavailable".to_string());
    }

    for key in ["battery", "temp", "network", "call", "screen"] {
        if let Some(Some(a)) = merged_probes.get(key) {
            current_alerts.push(a.clone());
        }
    }

    let reported_alerts: Vec<String> = if opts.since_last && prev_cursor.is_some() {
        current_alerts
            .iter()
            .filter(|a| !prev_health_alerts.contains(a.as_str()))
            .cloned()
            .collect()
    } else {
        current_alerts.clone()
    };

    // Build next cursor state (committed by caller AFTER output sink succeeds).
    let pending_cursor = if !opts.peek {
        // Active-set pruning: keep previously seen fingerprints ONLY while they remain active
        // (so dismissed-and-reposted notifications trigger again), plus ONLY the newly delivered
        // fingerprints (so capped notifications are NEVER dropped!). If notifications probe failed,
        // preserve previous seen list untouched.
        let mut next_seen: Vec<String> = if notif_available {
            if opts.pkg_filters.is_empty() {
                prev_seen_vec
                    .into_iter()
                    .filter(|fp| active_fp_set.contains(fp))
                    .collect()
            } else {
                // When filtering to a subset of packages, preserve prior seen fingerprints from
                // other packages alongside newly delivered ones.
                prev_seen_vec
            }
        } else {
            prev_seen_vec
        };
        let mut seen_dedup: HashSet<String> = next_seen.iter().cloned().collect();
        for fp in delivered_fps {
            if seen_dedup.insert(fp.clone()) {
                next_seen.push(fp);
            }
        }
        if next_seen.len() > MAX_CURSOR_FINGERPRINTS {
            next_seen = next_seen.split_off(next_seen.len() - MAX_CURSOR_FINGERPRINTS);
        }

        if sms_available
            && let (Some(uid), Some(max_id)) = (sms_user_id.as_ref(), delivered_max_sms)
        {
            sms_watermarks.insert(uid.clone(), max_id);
        }

        let probes_json: serde_json::Map<String, Value> = merged_probes
            .iter()
            .map(|(k, v)| (k.clone(), v.as_ref().map_or(Value::Null, |s| json!(s))))
            .collect();
        let legacy_sms_id = sms_user_id
            .as_deref()
            .and_then(|u| sms_watermarks.get(u).copied())
            .or_else(|| sms_watermarks.get("0").copied());

        Some(json!({
            "updated_at": unix_secs_f64(),
            "seen_notifications": next_seen,
            "last_sms_id": legacy_sms_id,
            "sms_watermarks": sms_watermarks,
            "health_probes": Value::Object(probes_json),
            "last_health_alerts": current_alerts,
        }))
    } else {
        None
    };

    let has_updates =
        !filtered_notifs.is_empty() || !filtered_sms.is_empty() || !reported_alerts.is_empty();

    let payload = json!({
        "ts": unix_secs_f64(),
        "cursor": opts.cursor,
        "since_last": opts.since_last,
        "peek": opts.peek,
        "cursor_reset": opts.reset,
        "cursor_updated": pending_cursor.is_some(),
        "has_updates": has_updates,
        "degraded": degraded,
        "notifications_available": notif_available,
        "notifications_error": notif_error,
        "notifications_count": filtered_notifs.len(),
        "notifications_more_pending": notifications_more_pending,
        "by_app": by_app,
        "sms_available": sms_available,
        "sms_error": sms_error,
        "sms_user_id": sms_user_id,
        "sms_count": filtered_sms.len(),
        "sms_more_pending": sms_more_pending,
        "sms": filtered_sms,
        "health_alerts": reported_alerts,
        "health": {
            "battery_pct": bat_pct,
            "temp_c": temp_c,
            "wifi_enabled": wifi_on,
            "mobile_data_enabled": data_on,
            "call_state": call_state,
            "locked": locked,
            "app_pkg": app_pkg,
        },
    });

    Ok(CollectedDigest {
        payload,
        pending_cursor,
    })
}

pub fn run_digest(
    adb: &dyn AdbClient,
    serial: &str,
    store: &DeviceStateStore,
    opts: &DigestOptions,
    lock_timeout: f64,
) -> Result<Value> {
    validate_digest_options(opts)?;
    // Serialize cursor read + selection + commit under device lock when mutating cursor state.
    let _lock = if !opts.peek {
        Some(store.lock(lock_timeout)?)
    } else {
        None
    };
    let collected = collect_digest_unlocked(adb, serial, store, opts)?;
    if let Some(ref next_cursor) = collected.pending_cursor {
        store.save_digest(&opts.cursor, next_cursor)?;
    }
    Ok(collected.payload)
}

fn clean_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) {
            continue;
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn format_digest_text(d: &Value) -> String {
    let bat = d["health"]["battery_pct"]
        .as_i64()
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "?".into());
    let wifi = match d["health"]["wifi_enabled"].as_bool() {
        Some(true) => "on",
        Some(false) => "off",
        None => "?",
    };
    let call = clean_inline(d["health"]["call_state"].as_str().unwrap_or("?"));
    let degraded: Vec<String> = d["degraded"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(clean_inline)
                .collect()
        })
        .unwrap_or_default();

    if d["has_updates"].as_bool() != Some(true) {
        if !degraded.is_empty() {
            return format!(
                "no new updates (degraded: {}; bat={bat} wifi={wifi} call={call})",
                degraded.join(", ")
            );
        }
        return format!("no new updates (bat={bat} wifi={wifi} call={call})");
    }

    let mut lines = Vec::new();
    let mut more_notes = Vec::new();
    if d["notifications_more_pending"].as_bool() == Some(true) {
        more_notes.push("more notifs pending");
    }
    if d["sms_more_pending"].as_bool() == Some(true) {
        more_notes.push("more sms pending");
    }
    let more_suffix = if more_notes.is_empty() {
        String::new()
    } else {
        format!(" [{}]", more_notes.join(", "))
    };
    lines.push(format!(
        "digest: {} notif(s), {} sms, {} alert(s){more_suffix} · bat={bat} wifi={wifi} call={call}",
        d["notifications_count"],
        d["sms_count"],
        d["health_alerts"].as_array().map(Vec::len).unwrap_or(0)
    ));
    if !degraded.is_empty() {
        lines.push(format!("degraded: {}", degraded.join(", ")));
    }
    if let Some(alerts) = d["health_alerts"].as_array()
        && !alerts.is_empty()
    {
        let joined: Vec<String> = alerts
            .iter()
            .filter_map(Value::as_str)
            .map(clean_inline)
            .collect();
        lines.push(format!("alerts: {}", joined.join(", ")));
    }
    if let Some(by_app) = d["by_app"].as_object() {
        for (pkg, items) in by_app {
            let arr = items.as_array().map(Vec::as_slice).unwrap_or(&[]);
            lines.push(format!("[{}] ({})", clean_inline(pkg), arr.len()));
            for it in arr {
                let title = clean_inline(it["title"].as_str().unwrap_or(""));
                let text = clean_inline(it["text"].as_str().unwrap_or(""));
                if !title.is_empty() && !text.is_empty() {
                    lines.push(format!("  - {title}: {text}"));
                } else if !title.is_empty() {
                    lines.push(format!("  - {title}"));
                } else if !text.is_empty() {
                    lines.push(format!("  - {text}"));
                }
            }
        }
    }
    if let Some(sms) = d["sms"].as_array()
        && !sms.is_empty()
    {
        lines.push(format!("[sms] ({})", sms.len()));
        for m in sms {
            let addr = clean_inline(m["address"].as_str().unwrap_or(""));
            let body = clean_inline(m["body"].as_str().unwrap_or(""));
            lines.push(format!("  - {addr}: {body}"));
        }
    }
    lines.join("\n")
}

fn open_private_jsonl_sink(p: &Path) -> Result<std::fs::File> {
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            PhontrolError::new("io_error", format!("Failed to create output dir: {e}"))
        })?;
    }
    let mut open_opts = OpenOptions::new();
    open_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let f = open_opts.open(p).map_err(|e| {
        PhontrolError::new(
            "io_error",
            format!("Failed to open JSONL output {}: {e}", p.display()),
        )
    })?;
    let meta = f.metadata().map_err(|e| {
        PhontrolError::new(
            "io_error",
            format!("Failed to stat JSONL output {}: {e}", p.display()),
        )
    })?;
    if !meta.is_file() {
        return Err(PhontrolError::validation(
            "invalid_output_path",
            format!("JSONL output {} must be a regular file.", p.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                PhontrolError::new(
                    "io_error",
                    format!("Failed to enforce 0600 permissions on {}: {e}", p.display()),
                )
            })?;
    }
    Ok(f)
}

/// Zero-token continuous alert watcher: polls every `interval_sec`, emitting/appending JSONL
/// events ONLY when new notifications, new SMS, or new health alerts appear.
/// Commits cursor ONLY after any `--out` write+flush succeeds so events are never silently lost.
#[allow(clippy::too_many_arguments)]
pub fn run_digest_follow(
    adb: &dyn AdbClient,
    serial: &str,
    store: &DeviceStateStore,
    base_opts: &DigestOptions,
    interval_sec: f64,
    duration_sec: Option<f64>,
    out_path: Option<&Path>,
    as_json: bool,
    lock_timeout: f64,
) -> Result<Value> {
    if base_opts.peek {
        return Err(PhontrolError::validation(
            "conflicting_flags",
            "Cannot combine `--follow` with `--peek`; follow mode must advance its cursor to suppress duplicate events.",
        ));
    }
    validate_digest_options(base_opts)?;
    if !interval_sec.is_finite() || !(0.2..=3600.0).contains(&interval_sec) {
        return Err(PhontrolError::validation(
            "invalid_interval",
            "--interval must be a finite number in 0.2..=3600 seconds.",
        ));
    }
    if let Some(d) = duration_sec
        && (!d.is_finite() || d <= 0.0 || d > 86_400.0)
    {
        return Err(PhontrolError::validation(
            "invalid_duration",
            "--duration must be a finite number in (0, 86400] seconds.",
        ));
    }

    let mut out_file = match out_path {
        Some(p) => Some(open_private_jsonl_sink(p)?),
        None => None,
    };

    let mut opts = base_opts.clone();
    opts.since_last = true;
    opts.peek = false;
    let started = Instant::now();
    let deadline = duration_sec.map(|d| started + Duration::from_secs_f64(d));
    let mut polls = 0u64;
    let mut failed_polls = 0u64;
    let mut last_error: Option<String> = None;
    let mut events_emitted = 0u64;

    loop {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            break;
        }
        polls += 1;
        let mut poll_opts = opts.clone();
        if polls > 1 {
            poll_opts.reset = false;
        }

        let poll_res = (|| -> Result<()> {
            let _lock = store.lock(lock_timeout)?;
            let collected = collect_digest_unlocked(adb, serial, store, &poll_opts)?;
            let d = &collected.payload;
            let has_updates = d["has_updates"].as_bool() == Some(true);
            if has_updates {
                let line = serde_json::to_string(d).unwrap_or_else(|_| "{}".into());
                if let Some(ref mut f) = out_file {
                    writeln!(f, "{line}").map_err(|e| {
                        PhontrolError::new(
                            "io_error",
                            format!("Failed writing digest event to JSONL output: {e}"),
                        )
                    })?;
                    f.flush().map_err(|e| {
                        PhontrolError::new(
                            "io_error",
                            format!("Failed flushing digest event to JSONL output: {e}"),
                        )
                    })?;
                }
                // Commit cursor ONLY after output sink has durably accepted the event!
                if let Some(ref next_cursor) = collected.pending_cursor {
                    store.save_digest(&poll_opts.cursor, next_cursor)?;
                }
                events_emitted += 1;
                if as_json {
                    println!("{line}");
                } else {
                    println!("{}", format_digest_text(d));
                }
            } else if let Some(ref next_cursor) = collected.pending_cursor {
                // Persist active-set pruning / health state transitions even on quiet polls.
                store.save_digest(&poll_opts.cursor, next_cursor)?;
            }
            Ok(())
        })();

        if let Err(e) = poll_res {
            if matches!(e.code.as_str(), "corrupt_cursor" | "io_error") {
                return Err(e);
            }
            failed_polls += 1;
            last_error = Some(e.message);
        }

        let sleep_dur = Duration::from_secs_f64(interval_sec);
        if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            thread::sleep(sleep_dur.min(rem));
        } else {
            thread::sleep(sleep_dur);
        }
    }

    if polls > 0 && failed_polls == polls {
        return Err(PhontrolError::device(
            "digest_follow_failed",
            format!(
                "All {polls} digest follow poll(s) failed: {}",
                last_error.unwrap_or_else(|| "device unreachable".into())
            ),
        ));
    }

    Ok(json!({
        "cursor": opts.cursor,
        "polls": polls,
        "failed_polls": failed_polls,
        "events_emitted": events_emitted,
        "out_path": out_path.map(|p| p.to_string_lossy().to_string()),
        "elapsed_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
    }))
}
