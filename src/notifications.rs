use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adb::{AdbClient, validate_package_name};
use crate::errors::{PhontrolError, Result};
use crate::screen::{MAX_LABEL_LEN, format_label};

pub const MAX_NOTIFICATIONS_CAP: usize = 100;

const SECTION_STOP_PREFIXES: &[&str] = &[
    "Enqueued Notification List",
    "Historical Notifications",
    "Snoozed notifications",
    "RankingHelper",
    "Archive",
    "NotificationHistory",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NotificationItem {
    pub package: String,
    pub user: i32,
    pub id: i32,
    pub title: String,
    pub text: String,
    pub subtext: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawNotificationItem {
    pub package: String,
    pub user: i32,
    pub id: i32,
    pub tag: String,
    pub raw_title: String,
    pub raw_text: String,
    pub raw_subtext: String,
    pub title: String,
    pub text: String,
    pub subtext: String,
}

pub fn parse_raw_notifications_dumpsys(
    raw: &str,
    pkg_filters: &[String],
) -> Result<Vec<RawNotificationItem>> {
    static RECORD_RE: OnceLock<Regex> = OnceLock::new();
    static EXTRA_RE: OnceLock<Regex> = OnceLock::new();

    if raw.trim().is_empty() {
        return Err(PhontrolError::new(
            "notifications_unavailable",
            "dumpsys notification returned empty output.",
        ));
    }
    let head: String = raw.chars().take(400).collect::<String>().to_lowercase();
    if head.contains("permission denial") || head.contains("can't find service: notification") {
        let first: String = raw
            .lines()
            .next()
            .unwrap_or("permission denied")
            .trim()
            .chars()
            .take(160)
            .collect();
        return Err(PhontrolError::new("notifications_unavailable", first));
    }

    let rec_re = RECORD_RE.get_or_init(|| {
        Regex::new(
            r"NotificationRecord\([^:]+:\s*pkg=(?P<pkg>[^\s]+)\s+user=UserHandle\{(?P<user>-?\d+)\}\s+id=(?P<id>-?\d+)(?:\s+tag=(?P<tag>[^\s)]+))?",
        )
        .unwrap()
    });
    let ext_re = EXTRA_RE.get_or_init(|| {
        Regex::new(r"^\s*android\.(?P<field>title|text|subText|bigText)=(?:String|SpannableString|CharSequence)?\s*\((?P<val>.*)\)\s*$").unwrap()
    });

    let mut records = Vec::new();
    let mut cur_pkg: Option<String> = None;
    let mut cur_user = 0i32;
    let mut cur_id = 0i32;
    let mut cur_tag = String::new();
    let mut raw_fields: HashMap<String, String> = HashMap::new();

    let flush = |cur_pkg: &mut Option<String>,
                 cur_user: i32,
                 cur_id: i32,
                 cur_tag: &mut String,
                 raw_fields: &mut HashMap<String, String>,
                 records: &mut Vec<RawNotificationItem>| {
        if let Some(pkg) = cur_pkg.take() {
            if pkg_filters.is_empty() || pkg_filters.iter().any(|p| p == &pkg) {
                let raw_title = raw_fields.get("title").cloned().unwrap_or_default();
                let raw_text = raw_fields
                    .get("bigText")
                    .or_else(|| raw_fields.get("text"))
                    .cloned()
                    .unwrap_or_default();
                let raw_subtext = raw_fields.get("subText").cloned().unwrap_or_default();
                let title = format_label(&raw_title, MAX_LABEL_LEN);
                let text = format_label(&raw_text, MAX_LABEL_LEN);
                let subtext = format_label(&raw_subtext, MAX_LABEL_LEN);
                records.push(RawNotificationItem {
                    package: pkg,
                    user: cur_user,
                    id: cur_id,
                    tag: std::mem::take(cur_tag),
                    raw_title,
                    raw_text,
                    raw_subtext,
                    title,
                    text,
                    subtext,
                });
            }
            cur_tag.clear();
            raw_fields.clear();
        }
    };

    for line in raw.lines() {
        let stripped = line.trim();
        if SECTION_STOP_PREFIXES
            .iter()
            .any(|p| stripped.starts_with(p))
        {
            flush(
                &mut cur_pkg,
                cur_user,
                cur_id,
                &mut cur_tag,
                &mut raw_fields,
                &mut records,
            );
            break;
        }
        if let Some(cap) = rec_re.captures(line) {
            flush(
                &mut cur_pkg,
                cur_user,
                cur_id,
                &mut cur_tag,
                &mut raw_fields,
                &mut records,
            );
            cur_pkg = Some(cap["pkg"].to_string());
            cur_user = cap["user"].parse().unwrap_or(0);
            cur_id = cap["id"].parse().unwrap_or(0);
            cur_tag = cap
                .name("tag")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            continue;
        }
        if cur_pkg.is_some()
            && let Some(cap) = ext_re.captures(line)
        {
            let trimmed = cap["val"].trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("null") {
                raw_fields.insert(cap["field"].to_string(), trimmed.to_string());
            }
        }
    }
    flush(
        &mut cur_pkg,
        cur_user,
        cur_id,
        &mut cur_tag,
        &mut raw_fields,
        &mut records,
    );
    Ok(records)
}

pub fn fetch_raw_notifications(
    adb: &dyn AdbClient,
    serial: &str,
    pkg_filters: &[String],
    timeout_sec: f64,
) -> Result<Vec<RawNotificationItem>> {
    for p in pkg_filters {
        validate_package_name(p)?;
    }
    let mut proc = adb.run(
        &["shell", "dumpsys notification --noredact"],
        Some(serial),
        timeout_sec,
        false,
    )?;
    if proc.returncode != 0
        || proc.stdout.contains("Unknown option")
        || proc.stdout.trim().is_empty()
    {
        proc = adb.run(
            &["shell", "dumpsys notification"],
            Some(serial),
            timeout_sec,
            false,
        )?;
    }
    if proc.returncode != 0 {
        return Err(PhontrolError::new(
            "notifications_unavailable",
            format!(
                "dumpsys notification exited with status {}.",
                proc.returncode
            ),
        ));
    }
    parse_raw_notifications_dumpsys(&proc.stdout, pkg_filters)
}

pub fn parse_notifications_dumpsys(
    raw: &str,
    pkg_filter: Option<&str>,
    max_items: usize,
) -> Result<(Vec<NotificationItem>, bool)> {
    let filters: Vec<String> = pkg_filter.map(|p| vec![p.to_string()]).unwrap_or_default();
    let mut records: Vec<NotificationItem> = parse_raw_notifications_dumpsys(raw, &filters)?
        .into_iter()
        .map(|r| NotificationItem {
            package: r.package,
            user: r.user,
            id: r.id,
            title: r.title,
            text: r.text,
            subtext: r.subtext,
        })
        .collect();
    let truncated = records.len() > max_items;
    if truncated {
        records.truncate(max_items);
    }
    Ok((records, truncated))
}

pub fn fetch_notifications(
    adb: &dyn AdbClient,
    serial: &str,
    max_items: usize,
    pkg_filter: Option<&str>,
    redact: bool,
    timeout_sec: f64,
) -> Result<Value> {
    if !(1..=MAX_NOTIFICATIONS_CAP).contains(&max_items) {
        return Err(PhontrolError::validation(
            "invalid_max",
            format!("--max must be between 1 and {MAX_NOTIFICATIONS_CAP}."),
        ));
    }
    if let Some(p) = pkg_filter {
        validate_package_name(p)?;
    }
    let cmd = if redact {
        "dumpsys notification"
    } else {
        "dumpsys notification --noredact"
    };
    let mut proc = adb.run(&["shell", cmd], Some(serial), timeout_sec, false)?;
    if (proc.returncode != 0
        || proc.stdout.contains("Unknown option")
        || proc.stdout.trim().is_empty())
        && !redact
    {
        proc = adb.run(
            &["shell", "dumpsys notification"],
            Some(serial),
            timeout_sec,
            false,
        )?;
    }
    if proc.returncode != 0 {
        let msg = if !proc.stderr.trim().is_empty() {
            proc.stderr.trim().to_string()
        } else if !proc.stdout.trim().is_empty() {
            proc.stdout.trim().to_string()
        } else {
            format!("dumpsys notification exited {}", proc.returncode)
        };
        return Err(PhontrolError::new("notifications_unavailable", msg));
    }
    let (items, truncated) = parse_notifications_dumpsys(&proc.stdout, pkg_filter, max_items)?;
    Ok(json!({
        "count": items.len(),
        "truncated": truncated,
        "redacted": redact,
        "package_filter": pkg_filter,
        "notifications": items,
    }))
}

// --- Hardened 2FA / OTP Extraction ---

fn is_bad_left_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '$' | ':' | '#' | '-')
}

fn is_bad_right_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ':' | '-')
}

pub fn extract_otp_from_text(
    text: &str,
    min_digits: usize,
    max_digits: usize,
) -> Option<(String, String)> {
    static KW_RE: OnceLock<Regex> = OnceLock::new();
    static NON_CODE_RE: OnceLock<Regex> = OnceLock::new();
    static PREFIXED_RE: OnceLock<Regex> = OnceLock::new();
    static SPLIT_RE: OnceLock<Regex> = OnceLock::new();
    static PLAIN_RE: OnceLock<Regex> = OnceLock::new();
    static NOISE_RE: OnceLock<Regex> = OnceLock::new();

    if text.trim().is_empty() {
        return None;
    }
    let noise_re = NOISE_RE.get_or_init(|| {
        Regex::new(
            r"(?:\+\d{1,3}[\s-]?\d{3}[\s-]?\d{3}|\b\d{3}-\d{3}-\d{4}\b|\b\d{4}-\d{2}-\d{2}\b)",
        )
        .unwrap()
    });
    let sanitized = noise_re.replace_all(text, " ").into_owned();

    let kw_re = KW_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:otp|code|verif(?:y|ication)|passcode|pin|security|confirm(?:ation)?|login|log\s*in|sign[\s-]*in|one[\s-]*time|2fa|auth(?:entication)?|token)\b").unwrap()
    });
    let non_code_re = NON_CODE_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:ending(?:\s+in)?|card|acct|account|order|ref(?:erence)?|invoice|last|ticket|case|id)\s*(?:#|no\.?)?\s*$").unwrap()
    });
    let prefixed_re = PREFIXED_RE.get_or_init(|| Regex::new(r"\b[A-Z]{1,2}-(\d{4,10})\b").unwrap());
    let split_re = SPLIT_RE.get_or_init(|| Regex::new(r"(\d{3})[\s-](\d{3})").unwrap());
    let plain_re = PLAIN_RE.get_or_init(|| Regex::new(r"(\d{4,10})").unwrap());

    let kw_spans: Vec<(usize, usize)> = kw_re
        .find_iter(&sanitized)
        .map(|m| (m.start(), m.end()))
        .collect();
    let has_keyword = !kw_spans.is_empty();

    // 1. Prefixed codes like G-123456
    for cap in prefixed_re.captures_iter(&sanitized) {
        let digits = &cap[1];
        if (min_digits..=max_digits).contains(&digits.len()) {
            return Some((digits.to_string(), cap[0].to_string()));
        }
    }

    // 2. Split 6-digit codes like 123-456 or 123 456
    if (min_digits..=max_digits).contains(&6) {
        for cap in split_re.captures_iter(&sanitized) {
            let m = cap.get(0).unwrap();
            let left_ok = sanitized[..m.start()]
                .chars()
                .next_back()
                .map(|c| !is_bad_left_char(c))
                .unwrap_or(true);
            let right_ok = sanitized[m.end()..]
                .chars()
                .next()
                .map(|c| !is_bad_right_char(c))
                .unwrap_or(true);
            if !left_ok || !right_ok {
                continue;
            }
            let near_kw = kw_spans.iter().any(|&(ks, ke)| {
                (ke <= m.start() && m.start() - ke <= 48) || (ks >= m.end() && ks - m.end() <= 48)
            });
            if has_keyword && near_kw {
                return Some((format!("{}{}", &cap[1], &cap[2]), m.as_str().to_string()));
            }
        }
    }

    // 3. Plain 4..10 digit tokens scored by proximity & direction to OTP keyword
    let mut candidates: Vec<(i32, i32, String, String)> = Vec::new();
    for cap in plain_re.captures_iter(&sanitized) {
        let m = cap.get(1).unwrap();
        let digits = m.as_str();
        if !(min_digits..=max_digits).contains(&digits.len()) {
            continue;
        }
        let left_ok = sanitized[..m.start()]
            .chars()
            .next_back()
            .map(|c| !is_bad_left_char(c))
            .unwrap_or(true);
        let right_ok = sanitized[m.end()..]
            .chars()
            .next()
            .map(|c| !is_bad_right_char(c))
            .unwrap_or(true);
        if !left_ok || !right_ok {
            continue;
        }
        let prefix_start = sanitized[..m.start()]
            .char_indices()
            .rev()
            .nth(28)
            .map(|(i, _)| i)
            .unwrap_or(0);
        if non_code_re.is_match(&sanitized[prefix_start..m.start()]) {
            continue;
        }

        let mut best_dist = 10_000i32;
        let mut follows_kw = false;
        for &(ks, ke) in &kw_spans {
            if ke <= m.start() {
                let d = (m.start() - ke) as i32;
                if d <= 32 {
                    if !follows_kw || d < best_dist {
                        best_dist = d;
                    }
                    follows_kw = true;
                }
            } else if ks >= m.end() {
                let d = (ks - m.end()) as i32;
                if d <= 32 && !follows_kw && d < best_dist {
                    best_dist = d;
                }
            }
        }
        let near_kw = best_dist <= 32;
        if !near_kw
            && digits.len() == 4
            && let Ok(yr) = digits.parse::<u32>()
            && (1990..=2099).contains(&yr)
        {
            continue;
        }
        if !near_kw && !has_keyword && digits.len() < 6 && sanitized.trim().len() > 24 {
            continue;
        }
        let tier = if follows_kw {
            3
        } else if near_kw {
            2
        } else if has_keyword {
            1
        } else {
            0
        };
        candidates.push((tier, -best_dist, digits.to_string(), m.as_str().to_string()));
    }

    candidates.sort_by_key(|c| std::cmp::Reverse((c.0, c.1)));
    candidates.into_iter().next().map(|(_, _, d, raw)| (d, raw))
}

pub fn extract_otp_from_items(
    items: &[NotificationItem],
    sender_filter: Option<&str>,
    min_digits: usize,
    max_digits: usize,
    ignore_sigs: Option<&HashSet<NotificationItem>>,
) -> Option<Value> {
    let needle = sender_filter
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    for item in items {
        if let Some(ign) = ignore_sigs
            && ign.contains(item)
        {
            continue;
        }
        if let Some(ref n) = needle {
            let hay = format!("{} {} {}", item.package, item.title, item.subtext).to_lowercase();
            if !hay.contains(n) {
                continue;
            }
        }
        let combined = [
            item.title.as_str(),
            item.text.as_str(),
            item.subtext.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        if let Some((code, raw_match)) = extract_otp_from_text(&combined, min_digits, max_digits) {
            return Some(json!({
                "code": code,
                "raw_match": raw_match,
                "package": item.package,
                "title": item.title,
                "text": item.text,
                "id": item.id,
            }));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn wait_for_otp(
    adb: &dyn AdbClient,
    serial: &str,
    sender_filter: Option<&str>,
    pkg_filter: Option<&str>,
    timeout: f64,
    interval: f64,
    since_now: bool,
    min_digits: usize,
    max_digits: usize,
) -> Result<Value> {
    if !(4..=max_digits).contains(&min_digits) || max_digits > 10 {
        return Err(PhontrolError::validation(
            "invalid_digits",
            "OTP digit bounds must satisfy 4 <= min_digits <= max_digits <= 10.",
        ));
    }
    if timeout < 0.0 {
        return Err(PhontrolError::validation(
            "invalid_timeout",
            "--timeout must be >= 0.",
        ));
    }
    if interval <= 0.0 {
        return Err(PhontrolError::validation(
            "invalid_interval",
            "--interval must be > 0.",
        ));
    }
    if let Some(p) = pkg_filter {
        validate_package_name(p)?;
    }

    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(timeout);

    let poll_items = |call_to: f64| -> Result<Vec<NotificationItem>> {
        let data = fetch_notifications(
            adb,
            serial,
            MAX_NOTIFICATIONS_CAP,
            pkg_filter,
            false,
            call_to.clamp(2.0, 12.0),
        )?;
        let items: Vec<NotificationItem> =
            serde_json::from_value(data["notifications"].clone()).unwrap_or_default();
        Ok(items)
    };

    let ignore_sigs: Option<HashSet<NotificationItem>> = if since_now {
        let base = poll_items(if timeout > 0.0 {
            timeout.min(10.0)
        } else {
            10.0
        })?;
        Some(base.into_iter().collect())
    } else {
        None
    };

    loop {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        let items = poll_items(if rem > 0.0 { rem } else { 5.0 })?;
        if let Some(mut hit) = extract_otp_from_items(
            &items,
            sender_filter,
            min_digits,
            max_digits,
            ignore_sigs.as_ref(),
        ) {
            hit["elapsed_sec"] = json!((started.elapsed().as_secs_f64() * 100.0).round() / 100.0);
            hit["since_now"] = json!(since_now);
            return Ok(hit);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PhontrolError::timeout(
                format!(
                    "No OTP notification matched within {:.1}s.",
                    started.elapsed().as_secs_f64()
                ),
                Some(
                    json!({ "checked_notifications": items.len(), "sender_filter": sender_filter }),
                ),
            ));
        }
        thread::sleep(Duration::from_secs_f64(interval).min(rem));
    }
}
