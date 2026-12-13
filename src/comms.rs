use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use crate::adb::{AdbClient, quote_shell_arg};
use crate::driver::PhoneDriver;
use crate::errors::{PhontrolError, Result};

/// Strictly validate and normalize a phone number (digits + optional leading `+`).
/// Blocks USSD/MMI codes (`*` / `#`) and URI/shell injection characters.
pub fn normalize_phone_number(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PhontrolError::validation(
            "invalid_phone_number",
            "Phone number cannot be empty.",
        ));
    }
    if trimmed.contains('*') || trimmed.contains('#') {
        return Err(PhontrolError::validation(
            "mmi_code_blocked",
            "Dialing MMI/USSD codes containing '*' or '#' is blocked for safety.",
        ));
    }
    let mut out = String::with_capacity(trimmed.len());
    for (idx, ch) in trimmed.chars().enumerate() {
        if ch == '+' && idx == 0 {
            out.push('+');
        } else if ch.is_ascii_digit() {
            out.push(ch);
        } else if matches!(ch, ' ' | '-' | '(' | ')' | '.') {
            continue;
        } else {
            return Err(PhontrolError::validation(
                "invalid_phone_number",
                format!("Invalid character {ch:?} in phone number {raw:?}."),
            ));
        }
    }
    let digits = out.strip_prefix('+').unwrap_or(&out);
    if !(3..=20).contains(&digits.len()) {
        return Err(PhontrolError::validation(
            "invalid_phone_number",
            format!("Phone number must contain 3..=20 digits, got {raw:?}."),
        ));
    }
    Ok(out)
}

/// Strictly validate an international E.164 phone number (`+` + 7..=15 digits) for WhatsApp/Telegram.
pub fn normalize_e164_number(raw: &str) -> Result<String> {
    let norm = normalize_phone_number(raw)?;
    let Some(digits) = norm.strip_prefix('+') else {
        return Err(PhontrolError::validation(
            "invalid_e164",
            format!(
                "Expected international E.164 phone number starting with '+' (e.g. +15551234567), got {raw:?}."
            ),
        ));
    };
    if !(7..=15).contains(&digits.len()) {
        return Err(PhontrolError::validation(
            "invalid_e164",
            format!("International phone number must have 7..=15 digits after '+', got {raw:?}."),
        ));
    }
    Ok(norm)
}

/// RFC 3986 percent-encoding for URL query values (UTF-8 safe).
pub fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Resolve the active Android foreground user ID (`am get-current-user`) for `--user` queries.
fn resolve_current_user_id(adb: &dyn AdbClient, serial: &str) -> Result<u32> {
    let out = adb.shell_args(serial, &["am", "get-current-user"], 5.0, false)?;
    let trimmed = out.trim();
    if let Ok(uid) = trimmed.parse::<u32>() {
        return Ok(uid);
    }
    if trimmed.is_empty() {
        // Fallback to user 0 only when `am get-current-user` is unsupported on mock/older shells.
        return Ok(0);
    }
    Err(PhontrolError::device(
        "user_id_unavailable",
        format!(
            "Could not determine active Android user ID from `am get-current-user`: {trimmed:?}"
        ),
    ))
}

/// Check `content query` command diagnostics without EVER interpolating record stdout into errors.
fn check_content_query_result(out: &crate::adb::CmdOutput, provider_label: &str) -> Result<()> {
    let stderr_low = out.stderr.to_lowercase();
    let stdout_starts_err = out
        .stdout
        .trim_start()
        .starts_with("Error while accessing provider:");
    let has_rows = out.stdout.lines().any(|l| l.starts_with("Row: "));

    if stderr_low.contains("permission denial")
        || stderr_low.contains("securityexception")
        || (stdout_starts_err
            && !has_rows
            && (out.stdout.contains("Permission Denial")
                || out.stdout.contains("SecurityException")))
    {
        return Err(PhontrolError::device(
            "provider_permission_denied",
            format!("Android denied shell read access to `{provider_label}` provider."),
        ));
    }
    if out.returncode != 0 || (stdout_starts_err && !has_rows) {
        let diag = if !out.stderr.trim().is_empty() {
            out.stderr.lines().next().unwrap_or("query failed").trim()
        } else {
            "provider query error"
        };
        return Err(PhontrolError::device(
            "provider_query_failed",
            format!(
                "Android `{provider_label}` provider query failed (exit {}): {diag}",
                out.returncode
            ),
        ));
    }
    Ok(())
}

/// Parse Android `content query` output for a fixed list of projected columns.
/// Anchors rows by sequential `Row: <idx> <first_col>=` to avoid inventing fake records from
/// multi-line message bodies, and requires all non-final projected columns to be present.
pub fn parse_content_query_rows(raw: &str, columns: &[&str]) -> Vec<BTreeMap<String, String>> {
    if columns.is_empty() {
        return Vec::new();
    }
    let first_col = columns[0];
    let mut raw_rows: Vec<String> = Vec::new();
    let mut expected_idx: usize = 0;

    for raw_line in raw.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let expected_prefix = format!("Row: {expected_idx} {first_col}=");
        if let Some(rest) = line.strip_prefix(&expected_prefix) {
            raw_rows.push(format!("{first_col}={rest}"));
            expected_idx += 1;
        } else if let Some(last) = raw_rows.last_mut() {
            last.push('\n');
            last.push_str(line);
        }
    }

    let mut out = Vec::with_capacity(raw_rows.len());
    for row_str in raw_rows {
        let mut positions: Vec<(usize, usize, &str)> = Vec::with_capacity(columns.len());
        let mut cursor = 0usize;
        let mut complete = true;
        for (idx, col) in columns.iter().enumerate() {
            let needle = if idx == 0 {
                format!("{col}=")
            } else {
                format!(", {col}=")
            };
            if let Some(rel) = row_str[cursor..].find(&needle) {
                let start = cursor + rel;
                let val_start = start + needle.len();
                positions.push((start, val_start, *col));
                cursor = val_start;
            } else {
                complete = false;
                break;
            }
        }
        if !complete || positions.len() != columns.len() {
            continue;
        }
        let mut map = BTreeMap::new();
        for i in 0..positions.len() {
            let (_, val_start, col) = positions[i];
            let val_end = if i + 1 < positions.len() {
                positions[i + 1].0
            } else {
                row_str.len()
            };
            let val = &row_str[val_start..val_end];
            if val == "NULL" {
                map.insert(col.to_string(), String::new());
            } else {
                map.insert(col.to_string(), val.to_string());
            }
        }
        out.push(map);
    }
    out
}

pub fn call_status(adb: &dyn AdbClient, serial: &str, timeout_sec: f64) -> Result<Value> {
    let proc = adb.shell_raw(serial, "dumpsys telephony.registry", timeout_sec, false)?;
    if proc.returncode != 0 {
        return Err(PhontrolError::device(
            "telephony_unavailable",
            format!(
                "dumpsys telephony.registry exited with status {}.",
                proc.returncode
            ),
        ));
    }
    let raw = &proc.stdout;
    static CALL_STATE_RE: OnceLock<Regex> = OnceLock::new();
    static VOICE_REG_RE: OnceLock<Regex> = OnceLock::new();
    static DATA_REG_RE: OnceLock<Regex> = OnceLock::new();
    static OP_RE: OnceLock<Regex> = OnceLock::new();

    let call_re = CALL_STATE_RE.get_or_init(|| Regex::new(r"mCallState=(\d+)").unwrap());
    let voice_re =
        VOICE_REG_RE.get_or_init(|| Regex::new(r"mVoiceRegState=\d+\(([^)]+)\)").unwrap());
    let data_re = DATA_REG_RE.get_or_init(|| Regex::new(r"mDataRegState=\d+\(([^)]+)\)").unwrap());
    let op_re = OP_RE.get_or_init(|| Regex::new(r"mOperatorAlphaLong=([^,\}\r\n]+)").unwrap());

    let mut max_state: Option<u32> = None;
    for cap in call_re.captures_iter(raw) {
        if let Ok(v) = cap[1].parse::<u32>() {
            max_state = Some(max_state.map_or(v, |cur| cur.max(v)));
        }
    }
    let (state_name, state_code) = match max_state {
        Some(0) => ("idle", Some(0u32)),
        Some(1) => ("ringing", Some(1u32)),
        Some(2) => ("offhook", Some(2u32)),
        Some(other) => ("unknown", Some(other)),
        None => ("unknown", None),
    };
    let voice_reg = voice_re
        .captures(raw)
        .map(|c| c[1].trim().to_string())
        .unwrap_or_else(|| "UNKNOWN".to_string());
    let data_reg = data_re
        .captures(raw)
        .map(|c| c[1].trim().to_string())
        .unwrap_or_else(|| "UNKNOWN".to_string());
    let operator = op_re
        .captures(raw)
        .map(|c| c[1].trim().to_string())
        .filter(|s| s != "null" && !s.is_empty())
        .unwrap_or_default();

    Ok(json!({
        "call_state": state_name,
        "call_state_code": state_code,
        "voice_reg_state": voice_reg,
        "data_reg_state": data_reg,
        "operator": operator,
    }))
}

fn check_am_start_output(out: &crate::adb::CmdOutput, context: &str) -> Result<()> {
    let combined = format!("{}\n{}", out.stdout, out.stderr);
    let low = combined.to_lowercase();
    if out.returncode != 0
        || low.contains("error:")
        || low.contains("exception")
        || low.contains("unable to resolve intent")
        || low.contains("securityexception")
    {
        let first_err = combined
            .lines()
            .find(|l| {
                let ll = l.to_lowercase();
                ll.contains("error") || ll.contains("exception") || ll.contains("unable")
            })
            .unwrap_or("intent failed")
            .trim();
        return Err(PhontrolError::new(
            "intent_failed",
            format!("{context} failed: {first_err}"),
        ));
    }
    Ok(())
}

pub fn call_dial(adb: &dyn AdbClient, serial: &str, number: &str) -> Result<Value> {
    let normalized = normalize_phone_number(number)?;
    let uri = format!("tel:{normalized}");
    let out = adb.shell_raw(
        serial,
        &format!(
            "am start -a android.intent.action.DIAL -d {}",
            quote_shell_arg(&uri)
        ),
        12.0,
        false,
    )?;
    check_am_start_output(&out, "call dial")?;
    Ok(json!({ "action": "dial", "number": normalized }))
}

pub fn call_place(adb: &dyn AdbClient, serial: &str, number: &str, confirm: bool) -> Result<Value> {
    let normalized = normalize_phone_number(number)?;
    if !confirm {
        return Err(PhontrolError::validation(
            "confirmation_required",
            "Refusing to place a live phone call without `--confirm` (use `phontrol call dial` to prefill the dialer safely).",
        ));
    }
    let uri = format!("tel:{normalized}");
    let out = adb.shell_raw(
        serial,
        &format!(
            "am start -a android.intent.action.CALL -d {}",
            quote_shell_arg(&uri)
        ),
        12.0,
        false,
    )?;
    check_am_start_output(&out, "call place")?;
    Ok(json!({ "action": "place", "number": normalized }))
}

pub fn call_answer(adb: &dyn AdbClient, serial: &str) -> Result<Value> {
    let before = call_status(adb, serial, 6.0)?;
    if before["call_state"].as_str() != Some("ringing") {
        return Err(PhontrolError::new(
            "no_incoming_call",
            format!(
                "Refusing to send KEYCODE_CALL when call_state is {:?} (expected \"ringing\").",
                before["call_state"].as_str().unwrap_or("unknown")
            ),
        ));
    }
    adb.shell_args(serial, &["input", "keyevent", "KEYCODE_CALL"], 8.0, true)?;
    let after = call_status(adb, serial, 6.0).ok();
    Ok(json!({
        "action": "answer_key_sent",
        "keycode": "KEYCODE_CALL",
        "after_state": after.and_then(|v| v["call_state"].as_str().map(ToString::to_string)),
    }))
}

pub fn call_end(adb: &dyn AdbClient, serial: &str) -> Result<Value> {
    let before = call_status(adb, serial, 6.0)?;
    if !matches!(before["call_state"].as_str(), Some("ringing" | "offhook")) {
        return Err(PhontrolError::new(
            "no_active_call",
            format!(
                "Refusing to send KEYCODE_ENDCALL when call_state is {:?}.",
                before["call_state"].as_str().unwrap_or("unknown")
            ),
        ));
    }
    adb.shell_args(serial, &["input", "keyevent", "KEYCODE_ENDCALL"], 8.0, true)?;
    let after = call_status(adb, serial, 6.0).ok();
    Ok(json!({
        "action": "end_key_sent",
        "keycode": "KEYCODE_ENDCALL",
        "after_state": after.and_then(|v| v["call_state"].as_str().map(ToString::to_string)),
    }))
}

fn normalize_mms_date_ms(raw_date: Option<i64>) -> Option<i64> {
    raw_date.map(|d| {
        if d > 0 && d < 100_000_000_000 {
            d.saturating_mul(1000)
        } else {
            d
        }
    })
}

fn pick_mms_address(entries: &[(String, String)], msg_type: &str) -> String {
    let valid: Vec<(&str, &str)> = entries
        .iter()
        .map(|(t, a)| (t.as_str(), a.trim()))
        .filter(|(_, a)| !a.is_empty() && !a.eq_ignore_ascii_case("insert-address-token"))
        .collect();
    if valid.is_empty() {
        return String::new();
    }
    if msg_type == "received" {
        if let Some((_, addr)) = valid.iter().find(|(t, _)| *t == "137") {
            return (*addr).to_string();
        }
        if let Some((_, addr)) = valid.iter().find(|(t, _)| *t == "151") {
            return (*addr).to_string();
        }
        return valid[0].1.to_string();
    }
    let mut tos: Vec<&str> = Vec::new();
    for (t, addr) in &valid {
        if *t == "151" && !tos.contains(addr) {
            tos.push(addr);
        }
    }
    if !tos.is_empty() {
        return tos.join(", ");
    }
    if let Some((_, addr)) = valid.iter().find(|(t, _)| *t == "137") {
        return (*addr).to_string();
    }
    valid[0].1.to_string()
}

fn fetch_mms_messages(
    adb: &dyn AdbClient,
    serial: &str,
    user_id: u32,
    box_name: &str,
    limit: usize,
    filter_low: Option<&str>,
) -> Result<Vec<Value>> {
    let mms_uri = match box_name {
        "inbox" => "content://mms/inbox",
        "sent" => "content://mms/sent",
        "all" => "content://mms",
        other => {
            return Err(PhontrolError::validation(
                "invalid_sms_box",
                format!("Invalid SMS box {other:?}; expected inbox, sent, or all."),
            ));
        }
    };
    let cols = ["_id", "date", "msg_box", "read", "ct_t", "sub"];
    let proj = cols.join(":");
    let out = adb.shell_raw(
        serial,
        &format!(
            "content query --user {user_id} --uri {mms_uri} --projection {proj} --sort {}",
            quote_shell_arg("date DESC")
        ),
        12.0,
        false,
    )?;
    check_content_query_result(&out, mms_uri)?;

    // Cap candidate scan to 200 (the max supported limit) when filtering by sender, or `limit` otherwise.
    let candidate_cap = if filter_low.is_some_and(|f| !f.is_empty()) {
        200usize
    } else {
        limit
    };
    let mut candidates = Vec::new();
    let mut ids = Vec::new();
    for row in parse_content_query_rows(&out.stdout, &cols) {
        let Some(id) = row.get("_id").and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        if id <= 0 {
            continue;
        }
        ids.push(id);
        candidates.push((id, row));
        if candidates.len() >= candidate_cap {
            break;
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    // Fetch text/plain bodies in bounded chunks of 50 numeric IDs.
    let mut bodies: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    let part_cols = ["mid", "ct", "text"];
    let part_proj = part_cols.join(":");
    for chunk in ids.chunks(50) {
        let id_csv = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let where_clause = format!("ct='text/plain' AND mid IN ({id_csv})");
        let p_out = adb.shell_raw(
            serial,
            &format!(
                "content query --user {user_id} --uri content://mms/part --projection {part_proj} --where {}",
                quote_shell_arg(&where_clause)
            ),
            12.0,
            false,
        )?;
        if check_content_query_result(&p_out, "content://mms/part").is_ok() {
            for prow in parse_content_query_rows(&p_out.stdout, &part_cols) {
                let Some(mid) = prow.get("mid").and_then(|s| s.parse::<i64>().ok()) else {
                    continue;
                };
                if let Some(txt) = prow.get("text")
                    && !txt.is_empty()
                {
                    bodies.entry(mid).or_default().push(txt.clone());
                }
            }
        }
    }

    // Fetch addresses in bulk via content://mms/addr, falling back per-message if unsupported.
    let mut addrs: BTreeMap<i64, Vec<(String, String)>> = BTreeMap::new();
    let addr_cols = ["msg_id", "type", "address"];
    let addr_proj = addr_cols.join(":");
    let mut bulk_addr_ok = true;
    for chunk in ids.chunks(50) {
        let id_csv = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let where_clause = format!("msg_id IN ({id_csv})");
        let a_out = adb.shell_raw(
            serial,
            &format!(
                "content query --user {user_id} --uri content://mms/addr --projection {addr_proj} --where {}",
                quote_shell_arg(&where_clause)
            ),
            12.0,
            false,
        )?;
        if check_content_query_result(&a_out, "content://mms/addr").is_ok() {
            for arow in parse_content_query_rows(&a_out.stdout, &addr_cols) {
                let Some(mid) = arow.get("msg_id").and_then(|s| s.parse::<i64>().ok()) else {
                    continue;
                };
                let t = arow.get("type").cloned().unwrap_or_default();
                let a = arow.get("address").cloned().unwrap_or_default();
                addrs.entry(mid).or_default().push((t, a));
            }
        } else {
            bulk_addr_ok = false;
            break;
        }
    }
    if !bulk_addr_ok {
        let per_cols = ["type", "address"];
        let per_proj = per_cols.join(":");
        for &id in &ids {
            let uri = format!("content://mms/{id}/addr");
            if let Ok(a_out) = adb.shell_raw(
                serial,
                &format!("content query --user {user_id} --uri {uri} --projection {per_proj}"),
                8.0,
                false,
            ) && check_content_query_result(&a_out, &uri).is_ok()
            {
                for arow in parse_content_query_rows(&a_out.stdout, &per_cols) {
                    let t = arow.get("type").cloned().unwrap_or_default();
                    let a = arow.get("address").cloned().unwrap_or_default();
                    addrs.entry(id).or_default().push((t, a));
                }
            }
        }
    }

    let mut messages = Vec::new();
    for (id, row) in candidates {
        let msg_type = match row.get("msg_box").map(String::as_str) {
            Some("1") => "received",
            Some("2") => "sent",
            Some("3") => "draft",
            Some("4") => "outbox",
            _ => "other",
        };
        let addr = addrs
            .get(&id)
            .map(|e| pick_mms_address(e, msg_type))
            .unwrap_or_default();
        if let Some(f) = filter_low
            && !f.is_empty()
            && !addr.to_lowercase().contains(f)
        {
            continue;
        }
        let body = bodies
            .get(&id)
            .filter(|parts| !parts.is_empty())
            .map(|parts| parts.join("\n"))
            .or_else(|| row.get("sub").filter(|s| !s.is_empty()).cloned())
            .unwrap_or_default();
        let ct_t = row.get("ct_t").map(String::as_str).unwrap_or("");
        let protocol = if ct_t.eq_ignore_ascii_case("text/plain") {
            "rcs"
        } else {
            "mms"
        };
        messages.push(json!({
            "id": id,
            "protocol": protocol,
            "address": addr,
            "date_ms": normalize_mms_date_ms(row.get("date").and_then(|s| s.parse::<i64>().ok())),
            "type": msg_type,
            "read": row.get("read").map(String::as_str) == Some("1"),
            "body": body,
        }));
        if messages.len() >= limit {
            break;
        }
    }
    Ok(messages)
}

pub fn sms_list(
    adb: &dyn AdbClient,
    serial: &str,
    box_name: &str,
    limit: usize,
    from_filter: Option<&str>,
) -> Result<Value> {
    sms_list_with_options(adb, serial, box_name, limit, from_filter, false)
}

pub fn sms_list_with_options(
    adb: &dyn AdbClient,
    serial: &str,
    box_name: &str,
    limit: usize,
    from_filter: Option<&str>,
    include_mms: bool,
) -> Result<Value> {
    let uri = match box_name {
        "inbox" => "content://sms/inbox",
        "sent" => "content://sms/sent",
        "all" => "content://sms",
        other => {
            return Err(PhontrolError::validation(
                "invalid_sms_box",
                format!("Invalid SMS box {other:?}; expected inbox, sent, or all."),
            ));
        }
    };
    if !(1..=200).contains(&limit) {
        return Err(PhontrolError::validation(
            "invalid_limit",
            "--limit must be in 1..=200.",
        ));
    }
    let user_id = resolve_current_user_id(adb, serial)?;
    let cols = ["_id", "address", "date", "type", "read", "body"];
    let proj = cols.join(":");
    let out = adb.shell_raw(
        serial,
        &format!(
            "content query --user {user_id} --uri {uri} --projection {proj} --sort {}",
            quote_shell_arg("date DESC")
        ),
        12.0,
        false,
    )?;
    check_content_query_result(&out, uri)?;

    let filter_low = from_filter.map(|s| s.trim().to_lowercase());
    let mut messages = Vec::new();
    for row in parse_content_query_rows(&out.stdout, &cols) {
        let addr = row.get("address").cloned().unwrap_or_default();
        if let Some(ref f) = filter_low
            && !f.is_empty()
            && !addr.to_lowercase().contains(f)
        {
            continue;
        }
        let msg_type = match row.get("type").map(String::as_str) {
            Some("1") => "received",
            Some("2") => "sent",
            Some("3") => "draft",
            _ => "other",
        };
        messages.push(json!({
            "id": row.get("_id").and_then(|s| s.parse::<i64>().ok()),
            "protocol": "sms",
            "address": addr,
            "date_ms": row.get("date").and_then(|s| s.parse::<i64>().ok()),
            "type": msg_type,
            "read": row.get("read").map(String::as_str) == Some("1"),
            "body": row.get("body").cloned().unwrap_or_default(),
        }));
        if messages.len() >= limit {
            break;
        }
    }

    if include_mms {
        let mms_msgs =
            fetch_mms_messages(adb, serial, user_id, box_name, limit, filter_low.as_deref())?;
        messages.extend(mms_msgs);
        messages.sort_by(|a, b| {
            let da = a["date_ms"].as_i64().unwrap_or(0);
            let db = b["date_ms"].as_i64().unwrap_or(0);
            let ia = a["id"].as_i64().unwrap_or(0);
            let ib = b["id"].as_i64().unwrap_or(0);
            let pa = a["protocol"].as_str().unwrap_or("");
            let pb = b["protocol"].as_str().unwrap_or("");
            db.cmp(&da)
                .then_with(|| ib.cmp(&ia))
                .then_with(|| pa.cmp(pb))
        });
        messages.truncate(limit);
    }

    Ok(json!({
        "box": box_name,
        "user_id": user_id,
        "include_mms": include_mms,
        "count": messages.len(),
        "messages": messages,
    }))
}

/// Read SMS inbox rows ordered by ascending `_id` (optionally filtered to `_id > after_id`)
/// for deterministic pagination without skipping older unread rows.
pub fn sms_list_since(
    adb: &dyn AdbClient,
    serial: &str,
    after_id: Option<i64>,
    limit: usize,
) -> Result<Value> {
    if !(1..=200).contains(&limit) {
        return Err(PhontrolError::validation(
            "invalid_limit",
            "SMS limit must be in 1..=200.",
        ));
    }
    let user_id = resolve_current_user_id(adb, serial)?;
    let uri = "content://sms/inbox";
    let cols = ["_id", "address", "date", "type", "read", "body"];
    let proj = cols.join(":");
    let cmd = if let Some(min_id) = after_id {
        format!(
            "content query --user {user_id} --uri {uri} --projection {proj} --where {} --sort {}",
            quote_shell_arg(&format!("_id>{min_id}")),
            quote_shell_arg("_id ASC")
        )
    } else {
        format!(
            "content query --user {user_id} --uri {uri} --projection {proj} --sort {}",
            quote_shell_arg("_id ASC")
        )
    };
    let out = adb.shell_raw(serial, &cmd, 12.0, false)?;
    check_content_query_result(&out, uri)?;

    let mut parsed: Vec<(i64, Value)> = Vec::new();
    for row in parse_content_query_rows(&out.stdout, &cols) {
        let Some(id) = row.get("_id").and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        if let Some(min_id) = after_id
            && id <= min_id
        {
            continue;
        }
        let msg_type = match row.get("type").map(String::as_str) {
            Some("1") => "received",
            Some("2") => "sent",
            Some("3") => "draft",
            _ => "other",
        };
        parsed.push((
            id,
            json!({
                "id": id,
                "address": row.get("address").cloned().unwrap_or_default(),
                "date_ms": row.get("date").and_then(|s| s.parse::<i64>().ok()),
                "type": msg_type,
                "read": row.get("read").map(String::as_str) == Some("1"),
                "body": row.get("body").cloned().unwrap_or_default(),
            }),
        ));
    }
    parsed.sort_by_key(|(id, _)| *id);
    let more_pending = parsed.len() > limit;
    let messages: Vec<Value> = parsed.into_iter().take(limit).map(|(_, v)| v).collect();

    Ok(json!({
        "box": "inbox",
        "user_id": user_id,
        "count": messages.len(),
        "more_pending": more_pending,
        "messages": messages,
    }))
}

fn resolve_default_sms_pkg(adb: &dyn AdbClient, serial: &str, user_id: u32) -> Option<String> {
    let cmd = format!("cmd role get-role-holders --user {user_id} android.app.role.SMS");
    if let Ok(out) = adb.shell_raw(serial, &cmd, 5.0, false)
        && out.returncode == 0
    {
        let pkg = out.stdout.trim();
        if !pkg.is_empty()
            && !pkg.contains(char::is_whitespace)
            && crate::adb::validate_package_name(pkg).is_ok()
        {
            return Some(pkg.to_string());
        }
    }
    None
}

pub fn sms_draft(adb: &dyn AdbClient, serial: &str, number: &str, body: &str) -> Result<Value> {
    let normalized = normalize_phone_number(number)?;
    if body.trim().is_empty() {
        return Err(PhontrolError::validation(
            "empty_message",
            "SMS body cannot be empty.",
        ));
    }
    if body.len() > 2000 {
        return Err(PhontrolError::validation(
            "message_too_long",
            "SMS body exceeds 2000-byte limit.",
        ));
    }
    let user_id = resolve_current_user_id(adb, serial)?;
    let sms_pkg = resolve_default_sms_pkg(adb, serial, user_id);
    let uri = format!("smsto:{normalized}");
    let pkg_flag = sms_pkg
        .as_deref()
        .map(|p| format!(" -p {}", quote_shell_arg(p)))
        .unwrap_or_default();
    let cmd = format!(
        "am start -a android.intent.action.SENDTO -d {}{pkg_flag} --es sms_body {} --ez exit_on_sent true",
        quote_shell_arg(&uri),
        quote_shell_arg(body)
    );
    let out = adb.shell_raw(serial, &cmd, 12.0, false)?;
    check_am_start_output(&out, "sms draft")?;
    Ok(json!({
        "action": "draft",
        "number": normalized,
        "sms_package": sms_pkg,
        "body_len": body.chars().count(),
    }))
}

const KNOWN_SMS_PACKAGES: &[&str] = &[
    "com.google.android.apps.messaging",
    "com.android.messaging",
    "com.android.mms",
    "com.samsung.android.messaging",
    "com.oneplus.mms",
    "com.miui.mms",
    "com.sonyericsson.conversations",
];

pub fn sms_send(
    driver: &PhoneDriver<'_>,
    number: &str,
    body: &str,
    confirm: bool,
) -> Result<Value> {
    let normalized = normalize_phone_number(number)?;
    if !confirm {
        return Err(PhontrolError::validation(
            "confirmation_required",
            "Refusing to send a live SMS without `--confirm` (use `phontrol sms draft` to prefill the composer safely).",
        ));
    }
    let draft = sms_draft(driver.adb, &driver.device.serial, &normalized, body)?;
    let expected_pkg = draft["sms_package"].as_str().map(ToString::to_string);

    // Wait up to 4s for the SMS composer to reach foreground with the draft body visible.
    let deadline = Instant::now() + Duration::from_secs(4);
    let trimmed_body = body.trim();
    let digits_tail: String = normalized
        .chars()
        .filter(char::is_ascii_digit)
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();

    loop {
        let (snap, _, _) = driver.capture_snapshot_once("off", 6.0)?;
        let pkg_ok = if let Some(ref exp) = expected_pkg {
            snap.app_pkg == *exp
        } else {
            KNOWN_SMS_PACKAGES.contains(&snap.app_pkg.as_str())
        };
        let body_visible = snap.elements.iter().any(|e| e.label.contains(trimmed_body));
        let recipient_visible = digits_tail.is_empty()
            || snap.elements.iter().any(|e| {
                let d: String = e.label.chars().filter(char::is_ascii_digit).collect();
                d.ends_with(&digits_tail)
            });

        if !snap.capture_uncertain && pkg_ok && body_visible && recipient_visible {
            let candidates: Vec<_> = snap
                .elements
                .iter()
                .filter(|e| {
                    let enabled = !e.states.iter().any(|s| s == "disabled");
                    let clickable = e.states.iter().any(|s| s == "clickable");
                    if !enabled || !clickable || e.bounds.w <= 0 || e.bounds.h <= 0 {
                        return false;
                    }
                    let rid = e.resource_id.to_lowercase();
                    let lbl = e.label.trim().to_lowercase();
                    let rid_match = rid.contains("send_message_button")
                        || rid.ends_with(":id/send_button")
                        || rid.ends_with(":id/send_sms_button");
                    let lbl_match = matches!(lbl.as_str(), "send" | "send sms" | "send message")
                        || lbl.starts_with("send sms");
                    rid_match || lbl_match
                })
                .collect();

            if candidates.len() == 1 {
                let btn = candidates[0];
                // Re-verify foreground package & draft immediately before tapping.
                let (cx, cy) = (btn.bounds.cx(), btn.bounds.cy());
                driver.tap(&format!("{cx},{cy}"), None, false, false, false)?;
                return Ok(json!({
                    "action": "send_tapped",
                    "number": normalized,
                    "sms_package": snap.app_pkg,
                    "body_len": body.chars().count(),
                    "tapped": [cx, cy],
                    "button_label": btn.label,
                    "note": "Send control tapped after verifying composer package, recipient, and draft text; confirm delivery in `phontrol sms list --box sent`.",
                }));
            }
            if candidates.len() > 1 {
                return Err(PhontrolError::new(
                    "send_button_ambiguous",
                    format!(
                        "SMS draft opened in {} for {normalized}, but found {} Send controls; leaving draft unsent for safety.",
                        snap.app_pkg,
                        candidates.len()
                    ),
                ));
            }
        }

        if Instant::now() >= deadline {
            return Err(PhontrolError::new(
                "send_verification_failed",
                format!(
                    "SMS draft opened for {normalized}, but could not verify foreground SMS composer ({:?}), recipient, draft text, and single clickable Send button; draft left unsent for safety.",
                    expected_pkg.as_deref().unwrap_or("default SMS app")
                ),
            ));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

pub fn contacts_list(
    adb: &dyn AdbClient,
    serial: &str,
    query: Option<&str>,
    limit: usize,
) -> Result<Value> {
    if !(1..=500).contains(&limit) {
        return Err(PhontrolError::validation(
            "invalid_limit",
            "--limit must be in 1..=500.",
        ));
    }
    let user_id = resolve_current_user_id(adb, serial)?;
    let cols = ["_id", "display_name", "data1", "starred"];
    let proj = cols.join(":");
    let out = adb.shell_raw(
        serial,
        &format!(
            "content query --user {user_id} --uri content://com.android.contacts/data/phones --projection {proj}"
        ),
        12.0,
        false,
    )?;
    check_content_query_result(&out, "content://com.android.contacts/data/phones")?;

    let q_low = query.map(|s| s.trim().to_lowercase());
    let mut seen = HashSet::new();
    let mut contacts = Vec::new();
    for row in parse_content_query_rows(&out.stdout, &cols) {
        let name = row.get("display_name").cloned().unwrap_or_default();
        let phone = row.get("data1").cloned().unwrap_or_default();
        if name.is_empty() && phone.is_empty() {
            continue;
        }
        if let Some(ref q) = q_low
            && !q.is_empty()
            && !name.to_lowercase().contains(q)
            && !phone.to_lowercase().contains(q)
        {
            continue;
        }
        let dedup_key = (name.to_lowercase(), phone.replace([' ', '-', '(', ')'], ""));
        if !seen.insert(dedup_key) {
            continue;
        }
        contacts.push(json!({
            "id": row.get("_id").and_then(|s| s.parse::<i64>().ok()),
            "name": name,
            "phone": phone,
            "starred": row.get("starred").map(String::as_str) == Some("1"),
        }));
        if contacts.len() >= limit {
            break;
        }
    }

    Ok(json!({
        "query": query,
        "user_id": user_id,
        "count": contacts.len(),
        "contacts": contacts,
    }))
}

pub fn msg_open_app(
    adb: &dyn AdbClient,
    serial: &str,
    app: &str,
    target: &str,
    text: &str,
) -> Result<Value> {
    if text.len() > 4000 {
        return Err(PhontrolError::validation(
            "message_too_long",
            "Message text exceeds 4000-byte limit.",
        ));
    }
    let (uri, pkg, normalized_target) = match app {
        "whatsapp" => {
            let e164 = normalize_e164_number(target)?;
            let digits = e164.strip_prefix('+').unwrap();
            let encoded = percent_encode_query(text);
            let u = if text.is_empty() {
                format!("https://wa.me/{digits}")
            } else {
                format!("https://wa.me/{digits}?text={encoded}")
            };
            (u, "com.whatsapp", e164)
        }
        "telegram" => {
            let trimmed = target.trim();
            let encoded = percent_encode_query(text);
            let (u, norm) = if trimmed.starts_with('+') {
                let e164 = normalize_e164_number(trimmed)?;
                let digits = e164.strip_prefix('+').unwrap();
                let u = if text.is_empty() {
                    format!("tg://resolve?phone={digits}")
                } else {
                    format!("tg://resolve?phone={digits}&text={encoded}")
                };
                (u, e164)
            } else {
                let user = trimmed.strip_prefix('@').unwrap_or(trimmed);
                if !(5..=32).contains(&user.len())
                    || !user.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(PhontrolError::validation(
                        "invalid_target",
                        format!(
                            "Invalid Telegram target {target:?}; provide a 5..=32 char username or E.164 phone number (+...)."
                        ),
                    ));
                }
                let u = if text.is_empty() {
                    format!("tg://resolve?domain={user}")
                } else {
                    format!("tg://resolve?domain={user}&text={encoded}")
                };
                (u, format!("@{user}"))
            };
            // Pin Telegram package so draft text never falls back to a default web browser.
            (u, "org.telegram.messenger", norm)
        }
        other => {
            return Err(PhontrolError::validation(
                "unsupported_app",
                format!("Unsupported messaging app {other:?}; expected whatsapp or telegram."),
            ));
        }
    };

    let _output = adb.open_uri(serial, &uri, None, Some(pkg), 15.0)?;
    Ok(json!({
        "app": app,
        "package": pkg,
        "target": normalized_target,
        "text_len": text.chars().count(),
    }))
}
