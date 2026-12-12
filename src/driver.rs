use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::ImageFormat;
use regex::Regex;
use serde_json::{Value, json};

use crate::adb::{AdbClient, ResolvedDevice, quote_shell_arg, validate_package_name};
use crate::errors::{PhontrolError, Result};
use crate::media::{
    ShotResult, capture_pil_image, frame_mean_diff, is_blank_image, take_screenshot,
};
use crate::ocr::run_ocr;
use crate::screen::{
    Element, Rect, ScreenSnapshot, assign_refs, compute_diff_lines, compute_view_lines,
    ocr_boxes_to_elements, parse_hierarchy_xml, render_full_text,
};
use crate::state::DeviceStateStore;
use crate::u2::{U2_IME_ID, u2_jsonrpc};
use crate::vision::{find_template_in_image, parse_crop_rect};

pub const SPARSE_TREE_OCR_THRESHOLD: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ref(String),
    Coord(i32, i32),
}

pub fn parse_target(raw: &str) -> Result<Target> {
    static REF_RE: OnceLock<Regex> = OnceLock::new();
    static COORD_RE: OnceLock<Regex> = OnceLock::new();
    let trimmed = raw.trim();
    let ref_re = REF_RE.get_or_init(|| Regex::new(r"^[0-9]+\.[0-9]+$").unwrap());
    if ref_re.is_match(trimmed) {
        let (ep_s, num_s) = trimmed.split_once('.').unwrap();
        let _: u64 = ep_s.parse().map_err(|_| {
            PhontrolError::validation("invalid_target", format!("Ref epoch out of range: {raw:?}"))
        })?;
        let _: u64 = num_s.parse().map_err(|_| {
            PhontrolError::validation("invalid_target", format!("Ref index out of range: {raw:?}"))
        })?;
        return Ok(Target::Ref(trimmed.to_string()));
    }
    let coord_re = COORD_RE.get_or_init(|| Regex::new(r"^(-?[0-9]+),(-?[0-9]+)$").unwrap());
    if let Some(cap) = coord_re.captures(trimmed) {
        let x: i32 = cap[1].parse().map_err(|_| {
            PhontrolError::validation(
                "invalid_coord",
                format!("Coordinate X out of range: {raw:?}"),
            )
        })?;
        let y: i32 = cap[2].parse().map_err(|_| {
            PhontrolError::validation(
                "invalid_coord",
                format!("Coordinate Y out of range: {raw:?}"),
            )
        })?;
        if x < 0 || y < 0 {
            return Err(PhontrolError::validation(
                "invalid_coord",
                format!("Coordinates must be non-negative: {raw:?}"),
            ));
        }
        return Ok(Target::Coord(x, y));
    }
    Err(PhontrolError::validation(
        "invalid_target",
        format!("Invalid target {raw:?}. Use a ref like '1.4' or coordinates like '360,780'."),
    ))
}

pub fn parse_coord(raw: &str) -> Result<(i32, i32)> {
    match parse_target(raw)? {
        Target::Coord(x, y) => Ok((x, y)),
        Target::Ref(_) => Err(PhontrolError::validation(
            "invalid_coord",
            format!("Expected coordinates 'x,y', got ref {raw:?}."),
        )),
    }
}

pub fn is_printable_ascii(text: &str) -> bool {
    text.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

pub fn encode_adb_input_text(text: &str) -> String {
    text.replace(' ', "%s")
}

fn key_map(name: &str) -> Option<&'static str> {
    match name {
        "home" => Some("KEYCODE_HOME"),
        "back" => Some("KEYCODE_BACK"),
        "enter" => Some("KEYCODE_ENTER"),
        "recents" => Some("KEYCODE_APP_SWITCH"),
        "power" => Some("KEYCODE_POWER"),
        "volup" => Some("KEYCODE_VOLUME_UP"),
        "voldown" => Some("KEYCODE_VOLUME_DOWN"),
        "tab" => Some("KEYCODE_TAB"),
        "del" => Some("KEYCODE_DEL"),
        "esc" => Some("KEYCODE_ESCAPE"),
        _ => None,
    }
}

fn parse_broadcast_result(output: &str) -> (Option<i32>, String) {
    static RES_RE: OnceLock<Regex> = OnceLock::new();
    let re = RES_RE.get_or_init(|| {
        Regex::new(r#"Broadcast completed:\s*result=(-?\d+)(?:,\s*data="([^"]*)")?"#).unwrap()
    });
    if let Some(cap) = re.captures(output) {
        let code = cap[1].parse::<i32>().ok();
        let data = cap
            .get(2)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        (code, data)
    } else {
        (None, String::new())
    }
}

pub struct PhoneDriver<'a> {
    pub adb: &'a dyn AdbClient,
    pub device: ResolvedDevice,
    pub store: DeviceStateStore,
    pub hierarchy_override: Option<Box<dyn Fn(f64) -> Result<String> + 'a>>,
}

impl<'a> PhoneDriver<'a> {
    pub fn new(adb: &'a dyn AdbClient, device: ResolvedDevice, store: DeviceStateStore) -> Self {
        Self {
            adb,
            device,
            store,
            hierarchy_override: None,
        }
    }

    pub fn dump_hierarchy_xml(&self, timeout_sec: f64) -> Result<String> {
        if let Some(ref ov) = self.hierarchy_override {
            return ov(timeout_sec);
        }
        // Fast path: on-device u2 JSON-RPC server over direct ADB socket.
        if let Ok(val) = u2_jsonrpc(
            self.adb,
            &self.device.serial,
            "dumpWindowHierarchy",
            json!([false, 50]),
            timeout_sec.min(6.0),
        ) && let Some(s) = val.as_str()
            && !s.trim().is_empty()
        {
            return Ok(s.to_string());
        }

        // Universal zero-APK fallback: `uiautomator dump`.
        let remote_tmp = format!("/sdcard/.phontrol-dump-{}.xml", std::process::id());
        let q = quote_shell_arg(&remote_tmp);
        let cmd = format!(
            "rm -f {q} && uiautomator dump {q} >/dev/null && cat {q}; ec=$?; rm -f {q}; exit $ec"
        );
        let proc = self
            .adb
            .shell_raw(&self.device.serial, &cmd, timeout_sec, false)?;
        if proc.returncode != 0 {
            let err = proc.stderr.trim();
            return Err(PhontrolError::new(
                "hierarchy_dump_failed",
                if err.is_empty() {
                    format!("uiautomator dump exited with code {}", proc.returncode)
                } else {
                    err.to_string()
                },
            ));
        }
        Ok(proc.stdout)
    }

    pub fn capture_snapshot_once(
        &self,
        ocr_mode: &str,
        timeout_sec: f64,
    ) -> Result<(ScreenSnapshot, Option<image::DynamicImage>, Option<Vec<u8>>)> {
        let before = self
            .adb
            .screen_meta(&self.device.serial, timeout_sec.min(6.0))?;
        let xml_text = self.dump_hierarchy_xml(timeout_sec.min(8.0))?;
        let (xml_rot, xml_pkg, elements, password_rects) = parse_hierarchy_xml(&xml_text);

        let app_pkg = if !before.app_pkg.is_empty() {
            before.app_pkg.clone()
        } else {
            xml_pkg
        };
        let mut width = before.width;
        let mut height = before.height;
        let rotation = if before.width > 0 {
            before.rotation
        } else {
            xml_rot
        };

        let need_ocr =
            ocr_mode == "on" || (ocr_mode == "auto" && elements.len() < SPARSE_TREE_OCR_THRESHOLD);

        let mut pil_img = None;
        let mut png_bytes = None;
        let mut ocr_elems = Vec::new();
        if need_ocr {
            let (img, raw_bytes) =
                capture_pil_image(self.adb, &self.device.serial, timeout_sec.min(10.0))?;
            if width == 0 || height == 0 {
                width = img.width() as i32;
                height = img.height() as i32;
            }
            let tmp = tempfile::Builder::new()
                .suffix(".png")
                .tempfile()
                .map_err(|e| {
                    PhontrolError::new("io_error", format!("Failed to create temp PNG: {e}"))
                })?;
            fs::write(tmp.path(), &raw_bytes).map_err(|e| {
                PhontrolError::new("io_error", format!("Failed to write temp PNG: {e}"))
            })?;
            let boxes = run_ocr(tmp.path(), timeout_sec.min(12.0))?;
            ocr_elems = ocr_boxes_to_elements(&boxes, &password_rects);
            pil_img = Some(img);
            png_bytes = Some(raw_bytes);
        }

        let after = self
            .adb
            .screen_meta(&self.device.serial, timeout_sec.min(6.0))?;
        let mut consistent = before.app_pkg == after.app_pkg
            && before.rotation == after.rotation
            && before.width == after.width
            && before.height == after.height;
        if let Some(ref img) = pil_img
            && width > 0
            && height > 0
            && (img.width() as i32 != width || img.height() as i32 != height)
        {
            consistent = false;
        }

        let snap = ScreenSnapshot {
            width,
            height,
            app_pkg,
            focus_window: before.focus_window,
            rotation,
            awake: before.awake,
            locked: before.locked,
            elements,
            ocr_elements: ocr_elems,
            capture_uncertain: !consistent,
        };
        Ok((snap, pil_img, png_bytes))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn capture_screen(
        &self,
        diff: bool,
        session: &str,
        ocr_mode: &str,
        max_elements: Option<usize>,
        max_ocr: Option<usize>,
        strict_capture: bool,
        shot_path: Option<&Path>,
    ) -> Result<Value> {
        let (mut snap, mut pil_img, mut png_bytes) = self.capture_snapshot_once(ocr_mode, 15.0)?;
        if snap.capture_uncertain {
            thread::sleep(Duration::from_millis(120));
            let retry = self.capture_snapshot_once(ocr_mode, 15.0)?;
            snap = retry.0;
            pil_img = retry.1;
            png_bytes = retry.2;
        }
        if snap.capture_uncertain && strict_capture {
            return Err(PhontrolError::new(
                "capture_uncertain",
                "Display state or orientation changed mid-capture across two attempts.",
            ));
        }

        if let Some(sp) = shot_path {
            if png_bytes.is_none() {
                let (img, raw) = capture_pil_image(self.adb, &self.device.serial, 10.0)?;
                pil_img = Some(img);
                png_bytes = Some(raw);
            }
            if let Some(parent) = sp.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    PhontrolError::new("io_error", format!("Failed to create dir: {e}"))
                })?;
            }
            let ext = sp
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            if ext == "jpg" || ext == "jpeg" {
                let img = pil_img.as_ref().unwrap();
                img.to_rgb8()
                    .save_with_format(sp, ImageFormat::Jpeg)
                    .map_err(|e| {
                        PhontrolError::new("io_error", format!("Failed to save JPEG: {e}"))
                    })?;
            } else {
                fs::write(sp, png_bytes.as_ref().unwrap()).map_err(|e| {
                    PhontrolError::new("io_error", format!("Failed to save PNG: {e}"))
                })?;
            }
        }

        let mut state = self.store.load_refs()?;
        state.generation += 1;
        state.next_ref = assign_refs(
            &mut snap.elements,
            &snap.app_pkg,
            snap.rotation,
            state.epoch,
            state.generation,
            state.next_ref,
            &mut state.ref_map,
        );
        self.store
            .update_ref_details(&mut state, &snap, &snap.elements);

        let (shown_tree, shown_ocr, tree_trunc, ocr_trunc) =
            compute_view_lines(&snap, max_elements, max_ocr);
        let truncated = tree_trunc || ocr_trunc;
        let ocr_enabled = ocr_mode == "on" || (ocr_mode == "auto" && !snap.ocr_elements.is_empty());

        let (mode, diff_lines) = if diff {
            compute_diff_lines(
                state.sessions.get(session),
                &snap,
                state.epoch,
                &shown_tree,
                &shown_ocr,
                ocr_enabled,
                max_elements,
                truncated,
            )
        } else {
            ("full".to_string(), Vec::new())
        };

        self.store.save_session_baseline(
            &mut state,
            session,
            &snap,
            &shown_tree,
            &shown_ocr,
            ocr_enabled,
            max_elements,
            truncated,
        );
        self.store.save_refs(&state)?;

        let app_display = if snap.app_pkg.is_empty() {
            "unknown"
        } else {
            &snap.app_pkg
        };
        let rendered = if mode == "no_change" {
            format!("no change (gen={} app={app_display})", state.generation)
        } else if mode == "diff" {
            format!(
                "diff gen={} app={app_display}\n{}",
                state.generation,
                diff_lines.join("\n")
            )
        } else {
            render_full_text(
                &snap,
                state.generation,
                &shown_tree,
                &shown_ocr,
                tree_trunc,
                ocr_trunc,
            )
        };

        Ok(json!({
            "mode": mode,
            "epoch": state.epoch,
            "gen": state.generation,
            "session": session,
            "app_pkg": snap.app_pkg,
            "focus_window": snap.focus_window,
            "width": snap.width,
            "height": snap.height,
            "rotation": snap.rotation,
            "awake": snap.awake,
            "locked": snap.locked,
            "ocr_used": !snap.ocr_elements.is_empty(),
            "capture_uncertain": snap.capture_uncertain,
            "truncated": truncated,
            "total_elements": snap.elements.len(),
            "total_ocr": snap.ocr_elements.len(),
            "elements": shown_tree.iter().map(Element::to_json).collect::<Vec<_>>(),
            "ocr": shown_ocr.iter().map(Element::to_json).collect::<Vec<_>>(),
            "diff_lines": diff_lines,
            "rendered": rendered,
            "shot_path": shot_path.map(|p| p.to_string_lossy().to_string()),
        }))
    }

    pub fn resolve_and_verify_ref(
        &self,
        ref_str: &str,
        verify: bool,
        strict_bounds: bool,
    ) -> Result<(i32, i32)> {
        let Some((ep_s, _)) = ref_str.split_once('.') else {
            return Err(PhontrolError::validation(
                "invalid_ref",
                format!("Invalid ref: {ref_str:?}"),
            ));
        };
        let ep: u64 = ep_s.parse().map_err(|_| {
            PhontrolError::validation("invalid_ref", format!("Invalid ref: {ref_str:?}"))
        })?;
        let state = self.store.load_refs()?;
        if ep != state.epoch {
            return Err(PhontrolError::stale_ref(format!(
                "Ref {ref_str} is from epoch {ep}, current epoch is {}. Run `phontrol screen`.",
                state.epoch
            )));
        }
        let Some(detail) = state.ref_details.get(ref_str) else {
            return Err(PhontrolError::stale_ref(format!(
                "Unknown ref {ref_str}. Run `phontrol screen` to refresh."
            )));
        };

        if !verify {
            return Ok((detail.bounds.cx(), detail.bounds.cy()));
        }

        let (live_snap, _, _) = self.capture_snapshot_once("off", 10.0)?;
        if live_snap.capture_uncertain {
            return Err(PhontrolError::stale_ref(format!(
                "Ref {ref_str} verification aborted: screen changed mid-capture. Run `phontrol screen`."
            )));
        }
        if live_snap.app_pkg != detail.app_pkg || live_snap.rotation != detail.rotation {
            return Err(PhontrolError::stale_ref(format!(
                "Ref {ref_str} is stale (app/rotation changed: {:?}/{} -> {:?}/{}).",
                detail.app_pkg, detail.rotation, live_snap.app_pkg, live_snap.rotation
            )));
        }
        if !detail.focus_window.is_empty() && live_snap.focus_window != detail.focus_window {
            return Err(PhontrolError::stale_ref(format!(
                "Ref {ref_str} is stale (focus window changed: {:?} -> {:?}).",
                detail.focus_window, live_snap.focus_window
            )));
        }

        let live_sibs: Vec<&Element> = live_snap
            .elements
            .iter()
            .filter(|e| {
                e.role == detail.role
                    && e.label == detail.label
                    && e.resource_id == detail.resource_id
                    && e.path == detail.path
            })
            .collect();
        if live_sibs.len() != detail.dup_count {
            return Err(PhontrolError::stale_ref(format!(
                "Ref {ref_str} is stale (sibling count changed: {} -> {}).",
                detail.dup_count,
                live_sibs.len()
            )));
        }
        let Some(live_elem) = live_sibs.iter().find(|e| e.dup_index == detail.dup_index) else {
            return Err(PhontrolError::stale_ref(format!(
                "Ref {ref_str} is no longer present on screen."
            )));
        };
        if strict_bounds {
            let dx = (live_elem.bounds.cx() - detail.bounds.cx()).abs();
            let dy = (live_elem.bounds.cy() - detail.bounds.cy()).abs();
            if dx > 40 || dy > 40 {
                return Err(PhontrolError::stale_ref(format!(
                    "Ref {ref_str} center shifted by ({dx},{dy})px (>40px with --strict-bounds)."
                )));
            }
        }
        Ok((live_elem.bounds.cx(), live_elem.bounds.cy()))
    }

    pub fn tap(
        &self,
        target: &str,
        long_ms: Option<u32>,
        double: bool,
        verify: bool,
        strict_bounds: bool,
    ) -> Result<Value> {
        let (x, y) = match parse_target(target)? {
            Target::Ref(r) => self.resolve_and_verify_ref(&r, verify, strict_bounds)?,
            Target::Coord(x, y) => (x, y),
        };
        let xs = x.to_string();
        let ys = y.to_string();
        if let Some(ms) = long_ms {
            if !(50..=600_000).contains(&ms) {
                return Err(PhontrolError::validation(
                    "invalid_duration",
                    "--long must be in 50..=600000 ms.",
                ));
            }
            let mss = ms.to_string();
            let timeout = ((ms as f64) / 1000.0 + 10.0).clamp(15.0, 620.0);
            self.adb.shell_args(
                &self.device.serial,
                &["input", "swipe", &xs, &ys, &xs, &ys, &mss],
                timeout,
                true,
            )?;
        } else if double {
            self.adb
                .shell_args(&self.device.serial, &["input", "tap", &xs, &ys], 10.0, true)?;
            thread::sleep(Duration::from_millis(80));
            self.adb
                .shell_args(&self.device.serial, &["input", "tap", &xs, &ys], 10.0, true)?;
        } else {
            self.adb
                .shell_args(&self.device.serial, &["input", "tap", &xs, &ys], 10.0, true)?;
        }
        self.store.record_ui_event(
            if long_ms.is_some() { "hold" } else { "tap" },
            x,
            y,
            Some(target),
        );
        Ok(json!({
            "target": target,
            "x": x,
            "y": y,
            "long_ms": long_ms,
            "double": double,
        }))
    }

    pub fn hold(
        &self,
        target: &str,
        duration_ms: u32,
        verify: bool,
        strict_bounds: bool,
    ) -> Result<Value> {
        if duration_ms < 50 {
            return Err(PhontrolError::validation(
                "invalid_duration",
                "--ms must be >= 50.",
            ));
        }
        let mut res = self.tap(target, Some(duration_ms), false, verify, strict_bounds)?;
        res["duration_ms"] = json!(duration_ms);
        Ok(res)
    }

    pub fn swipe(&self, start: &str, end: &str, duration_ms: u32) -> Result<Value> {
        let (x1, y1) = parse_coord(start)?;
        let (x2, y2) = parse_coord(end)?;
        if !(10..=600_000).contains(&duration_ms) {
            return Err(PhontrolError::validation(
                "invalid_duration",
                "Swipe duration must be in 10..=600000 ms.",
            ));
        }
        let (a, b, c, d, m) = (
            x1.to_string(),
            y1.to_string(),
            x2.to_string(),
            y2.to_string(),
            duration_ms.to_string(),
        );
        let timeout = ((duration_ms as f64) / 1000.0 + 10.0).clamp(15.0, 620.0);
        self.adb.shell_args(
            &self.device.serial,
            &["input", "swipe", &a, &b, &c, &d, &m],
            timeout,
            true,
        )?;
        self.store
            .record_ui_event("swipe", x1, y1, Some(&format!("{x1},{y1}->{x2},{y2}")));
        Ok(json!({
            "start": [x1, y1],
            "end": [x2, y2],
            "duration_ms": duration_ms,
        }))
    }

    pub fn scroll(&self, direction: &str, distance: f64, duration_ms: u32) -> Result<Value> {
        if !matches!(direction, "up" | "down" | "left" | "right") {
            return Err(PhontrolError::validation(
                "invalid_direction",
                format!("Invalid scroll direction: {direction:?}"),
            ));
        }
        if !distance.is_finite() || !(0.1..=0.9).contains(&distance) {
            return Err(PhontrolError::validation(
                "invalid_distance",
                "--distance must be in 0.1..0.9.",
            ));
        }
        let meta = self.adb.screen_meta(&self.device.serial, 8.0)?;
        let w = if meta.width > 0 { meta.width } else { 720 };
        let h = if meta.height > 0 { meta.height } else { 1560 };
        let cx = w / 2;
        let cy = h / 2;
        let dx = ((w as f64 * distance) / 2.0) as i32;
        let dy = ((h as f64 * distance) / 2.0) as i32;
        let (start, end) = match direction {
            "down" => (
                format!("{cx},{}", (cy + dy).min(h - 10)),
                format!("{cx},{}", (cy - dy).max(10)),
            ),
            "up" => (
                format!("{cx},{}", (cy - dy).max(10)),
                format!("{cx},{}", (cy + dy).min(h - 10)),
            ),
            "right" => (
                format!("{},{cy}", (cx + dx).min(w - 10)),
                format!("{},{cy}", (cx - dx).max(10)),
            ),
            _ => (
                format!("{},{cy}", (cx - dx).max(10)),
                format!("{},{cy}", (cx + dx).min(w - 10)),
            ),
        };
        let mut res = self.swipe(&start, &end, duration_ms)?;
        res["direction"] = json!(direction);
        Ok(res)
    }

    pub fn tap_text(
        &self,
        query: &str,
        exact: bool,
        ocr_mode: &str,
        index: Option<usize>,
        long_ms: Option<u32>,
        double: bool,
    ) -> Result<Value> {
        let needle = query.trim();
        if needle.is_empty() {
            return Err(PhontrolError::validation(
                "invalid_query",
                "Query string cannot be empty.",
            ));
        }
        let needle_low = needle.to_lowercase();
        let matches = |label: &str| -> bool {
            let l = label.trim().to_lowercase();
            if exact {
                l == needle_low
            } else {
                l.contains(&needle_low)
            }
        };

        let collect = |snap: &ScreenSnapshot| -> Vec<Element> {
            let tree_hits: Vec<Element> = snap
                .elements
                .iter()
                .filter(|e| !e.label.is_empty() && matches(&e.label))
                .cloned()
                .collect();
            let mut ocr_hits: Vec<Element> = Vec::new();
            for o in &snap.ocr_elements {
                if o.label.is_empty() || !matches(&o.label) {
                    continue;
                }
                let dup = tree_hits.iter().any(|t| {
                    t.label.trim().eq_ignore_ascii_case(o.label.trim())
                        && t.bounds.intersects(&o.bounds)
                });
                if !dup {
                    ocr_hits.push(o.clone());
                }
            }
            let mut all = tree_hits;
            all.extend(ocr_hits);
            all
        };

        let capture_certain = |mode: &str| -> Result<ScreenSnapshot> {
            let (mut s, _, _) = self.capture_snapshot_once(mode, 15.0)?;
            if s.capture_uncertain {
                thread::sleep(Duration::from_millis(120));
                s = self.capture_snapshot_once(mode, 15.0)?.0;
            }
            if s.capture_uncertain {
                return Err(PhontrolError::new(
                    "capture_uncertain",
                    "Screen changed mid-capture across two attempts; refusing to tap stale coordinates.",
                ));
            }
            Ok(s)
        };

        let first_mode = if ocr_mode == "on" { "on" } else { "off" };
        let snap = capture_certain(first_mode)?;
        let mut candidates = collect(&snap);
        if candidates.is_empty() && ocr_mode == "fallback" {
            let snap2 = capture_certain("on")?;
            candidates = collect(&snap2);
        }

        if candidates.is_empty() {
            return Err(PhontrolError::validation(
                "not_found",
                format!("No element matching {query:?} found on screen."),
            ));
        }

        let chosen = if let Some(idx) = index {
            if idx >= candidates.len() {
                return Err(PhontrolError::validation(
                    "invalid_index",
                    format!(
                        "--index {idx} out of range (found {} match(es)).",
                        candidates.len()
                    ),
                ));
            }
            &candidates[idx]
        } else if candidates.len() > 1 {
            let preview: Vec<String> = candidates
                .iter()
                .enumerate()
                .take(5)
                .map(|(i, e)| {
                    format!(
                        "[{i}] {} {:?} @{},{}",
                        e.source,
                        e.label,
                        e.bounds.cx(),
                        e.bounds.cy()
                    )
                })
                .collect();
            return Err(PhontrolError::validation(
                "ambiguous_match",
                format!(
                    "Multiple matches ({}) for {query:?}; pass --index N: {}",
                    candidates.len(),
                    preview.join("; ")
                ),
            ));
        } else {
            &candidates[0]
        };

        let coord = format!("{},{}", chosen.bounds.cx(), chosen.bounds.cy());
        let tap_res = self.tap(&coord, long_ms, double, false, false)?;
        Ok(json!({
            "query": query,
            "matched_label": chosen.label,
            "source": chosen.source,
            "role": chosen.role,
            "x": tap_res["x"],
            "y": tap_res["y"],
            "match_count": candidates.len(),
            "index": index.unwrap_or(0),
            "long_ms": long_ms,
            "double": double,
        }))
    }

    pub fn read_list(
        &self,
        direction: &str,
        max_screens: usize,
        max_items: usize,
        distance: f64,
    ) -> Result<Value> {
        if !matches!(direction, "down" | "up") {
            return Err(PhontrolError::validation(
                "invalid_direction",
                "--direction must be 'down' or 'up'.",
            ));
        }
        if !(1..=20).contains(&max_screens) {
            return Err(PhontrolError::validation(
                "invalid_max_screens",
                "--max-screens must be 1..20.",
            ));
        }
        if !(1..=1000).contains(&max_items) {
            return Err(PhontrolError::validation(
                "invalid_max_items",
                "--max-items must be 1..1000.",
            ));
        }
        if !distance.is_finite() || !(0.1..=0.9).contains(&distance) {
            return Err(PhontrolError::validation(
                "invalid_distance",
                "--distance must be in 0.1..0.9.",
            ));
        }

        let mut collected: Vec<Value> = Vec::new();
        let mut collected_keys: Vec<String> = Vec::new();
        let mut initial_app = String::new();
        let mut stop_reason = "max_screens";
        let mut screens_read = 0usize;

        for page in 0..max_screens {
            let (snap, _, _) = self.capture_snapshot_once("off", 15.0)?;
            if page == 0 {
                initial_app = snap.app_pkg.clone();
            } else if snap.app_pkg != initial_app {
                stop_reason = "app_changed";
                break;
            }
            screens_read += 1;

            let mut page_items: Vec<(String, Value)> = Vec::new();
            for e in &snap.elements {
                if e.label.is_empty() {
                    continue;
                }
                let key = format!("{}\0{}\0{}", e.role, e.label, e.resource_id);
                page_items.push((
                    key,
                    json!({
                        "role": e.role,
                        "label": e.label,
                        "x": e.bounds.cx(),
                        "y": e.bounds.cy(),
                        "resource_id": e.resource_id,
                    }),
                ));
            }
            let page_keys: Vec<String> = page_items.iter().map(|(k, _)| k.clone()).collect();

            if page == 0 {
                for (k, v) in page_items {
                    if collected.len() >= max_items {
                        stop_reason = "max_items";
                        break;
                    }
                    collected_keys.push(k);
                    collected.push(v);
                }
            } else {
                let overlap = if direction == "down" {
                    let max_ov = collected_keys.len().min(page_keys.len());
                    (1..=max_ov)
                        .rev()
                        .find(|&k| collected_keys[collected_keys.len() - k..] == page_keys[..k])
                        .unwrap_or(0)
                } else {
                    let max_ov = collected_keys.len().min(page_keys.len());
                    (1..=max_ov)
                        .rev()
                        .find(|&k| page_keys[page_keys.len() - k..] == collected_keys[..k])
                        .unwrap_or(0)
                };

                let new_slice: Vec<(String, Value)> = if direction == "down" {
                    page_items.into_iter().skip(overlap).collect()
                } else {
                    let take_n = page_items.len().saturating_sub(overlap);
                    page_items.into_iter().take(take_n).collect()
                };

                if new_slice.is_empty() {
                    stop_reason = "end_of_list";
                    break;
                }
                let room = max_items.saturating_sub(collected.len());
                if room == 0 {
                    stop_reason = "max_items";
                    break;
                }
                let truncated_now = new_slice.len() > room;
                if direction == "down" {
                    for (k, v) in new_slice.into_iter().take(room) {
                        collected_keys.push(k);
                        collected.push(v);
                    }
                } else {
                    let mut prep_k = Vec::new();
                    let mut prep_v = Vec::new();
                    for (k, v) in new_slice
                        .into_iter()
                        .rev()
                        .take(room)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                    {
                        prep_k.push(k);
                        prep_v.push(v);
                    }
                    prep_k.extend(collected_keys);
                    prep_v.extend(collected);
                    collected_keys = prep_k;
                    collected = prep_v;
                }
                if truncated_now || collected.len() >= max_items {
                    stop_reason = "max_items";
                    break;
                }
            }

            if page + 1 < max_screens {
                // Re-verify foreground app hasn't changed before scrolling.
                let meta_now = self.adb.screen_meta(&self.device.serial, 6.0)?;
                if meta_now.app_pkg != initial_app {
                    stop_reason = "app_changed";
                    break;
                }
                self.scroll(direction, distance, 350)?;
                thread::sleep(Duration::from_millis(300));
            }
        }

        Ok(json!({
            "app_pkg": initial_app,
            "direction": direction,
            "screens_read": screens_read,
            "count": collected.len(),
            "stop_reason": stop_reason,
            "items": collected,
        }))
    }

    pub fn rotate(&self, mode: &str) -> Result<Value> {
        let cleaned = mode.trim().to_lowercase();
        let fixed_map = |m: &str| match m {
            "portrait" | "0" => Some("0"),
            "landscape" | "90" => Some("1"),
            "180" => Some("2"),
            "270" => Some("3"),
            _ => None,
        };
        if cleaned != "auto" && fixed_map(&cleaned).is_none() {
            return Err(PhontrolError::validation(
                "invalid_rotation",
                format!(
                    "Invalid rotation {mode:?}; expected auto, portrait, landscape, 0, 90, 180, or 270."
                ),
            ));
        }
        let user = self.current_android_user();
        let prev_accel = self
            .adb
            .shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    &user,
                    "get",
                    "system",
                    "accelerometer_rotation",
                ],
                8.0,
                false,
            )?
            .trim()
            .to_string();
        let prev_rot = self
            .adb
            .shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    &user,
                    "get",
                    "system",
                    "user_rotation",
                ],
                8.0,
                false,
            )?
            .trim()
            .to_string();

        if cleaned == "auto" {
            self.adb.shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    &user,
                    "put",
                    "system",
                    "accelerometer_rotation",
                    "1",
                ],
                8.0,
                true,
            )?;
            let cur_accel = self
                .adb
                .shell_args(
                    &self.device.serial,
                    &[
                        "settings",
                        "--user",
                        &user,
                        "get",
                        "system",
                        "accelerometer_rotation",
                    ],
                    8.0,
                    true,
                )?
                .trim()
                .to_string();
            if cur_accel != "1" {
                return Err(PhontrolError::new(
                    "rotate_failed",
                    format!("Expected accelerometer_rotation=1, read back {cur_accel:?}."),
                ));
            }
            return Ok(json!({
                "mode": "auto",
                "user": user,
                "previous": {"accelerometer_rotation": prev_accel, "user_rotation": prev_rot},
                "current": {"accelerometer_rotation": cur_accel, "user_rotation": prev_rot},
            }));
        }

        let target_rot = fixed_map(&cleaned).unwrap();
        self.adb.shell_args(
            &self.device.serial,
            &[
                "settings",
                "--user",
                &user,
                "put",
                "system",
                "user_rotation",
                target_rot,
            ],
            8.0,
            true,
        )?;
        self.adb.shell_args(
            &self.device.serial,
            &[
                "settings",
                "--user",
                &user,
                "put",
                "system",
                "accelerometer_rotation",
                "0",
            ],
            8.0,
            true,
        )?;
        let cur_accel = self
            .adb
            .shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    &user,
                    "get",
                    "system",
                    "accelerometer_rotation",
                ],
                8.0,
                true,
            )?
            .trim()
            .to_string();
        let cur_rot = self
            .adb
            .shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    &user,
                    "get",
                    "system",
                    "user_rotation",
                ],
                8.0,
                true,
            )?
            .trim()
            .to_string();
        if cur_accel != "0" || cur_rot != target_rot {
            return Err(PhontrolError::new(
                "rotate_failed",
                format!(
                    "Rotation readback mismatch (accel={cur_accel:?}, user_rotation={cur_rot:?})."
                ),
            ));
        }
        Ok(json!({
            "mode": cleaned,
            "user": user,
            "previous": {"accelerometer_rotation": prev_accel, "user_rotation": prev_rot},
            "current": {"accelerometer_rotation": cur_accel, "user_rotation": cur_rot},
        }))
    }

    pub fn set_theme(&self, mode: &str) -> Result<Value> {
        let cleaned = mode.trim().to_lowercase();
        let arg = match cleaned.as_str() {
            "light" => "no",
            "dark" => "yes",
            "auto" => "auto",
            _ => {
                return Err(PhontrolError::validation(
                    "invalid_theme",
                    format!("Invalid theme {mode:?}; expected light, dark, or auto."),
                ));
            }
        };
        self.adb.shell_args(
            &self.device.serial,
            &["cmd", "uimode", "night", arg],
            8.0,
            true,
        )?;
        let readback = self
            .adb
            .shell_args(&self.device.serial, &["cmd", "uimode", "night"], 8.0, true)?
            .trim()
            .to_string();
        let expected = format!("night mode: {arg}");
        if !readback.to_lowercase().contains(&expected) {
            return Err(PhontrolError::new(
                "theme_mismatch",
                format!("Requested theme {cleaned:?}, got readback {readback:?}."),
            ));
        }
        Ok(json!({ "theme": cleaned, "night_mode": arg, "readback": readback }))
    }

    pub fn clipboard_get(&self) -> Result<Value> {
        let val = u2_jsonrpc(
            self.adb,
            &self.device.serial,
            "getClipboard",
            json!([]),
            8.0,
        )
        .map_err(|e| {
            PhontrolError::new(
                "clipboard_unavailable",
                format!("Failed to read clipboard: {e}"),
            )
        })?;
        let Some(s) = val.as_str() else {
            return Err(PhontrolError::new(
                "clipboard_unavailable",
                "Android returned null clipboard (Android 10+ restricts background clipboard reads).",
            ));
        };
        Ok(json!({ "text": s, "chars": s.chars().count() }))
    }

    pub fn clipboard_set(&self, text: &str) -> Result<Value> {
        u2_jsonrpc(
            self.adb,
            &self.device.serial,
            "setClipboard",
            json!(["phontrol", text]),
            8.0,
        )
        .map_err(|e| {
            PhontrolError::new(
                "clipboard_unavailable",
                format!("Failed to set clipboard: {e}"),
            )
        })?;
        Ok(json!({ "set": true, "chars": text.chars().count() }))
    }

    pub fn press_key(&self, key: &str) -> Result<Value> {
        static RAW_KEY_RE: OnceLock<Regex> = OnceLock::new();
        let cleaned = key.trim();
        let low = cleaned.to_lowercase();
        let keycode = if let Some(kc) = key_map(&low) {
            kc.to_string()
        } else {
            let re =
                RAW_KEY_RE.get_or_init(|| Regex::new(r"^(?:KEYCODE_[A-Z0-9_]+|\d+)$").unwrap());
            if re.is_match(cleaned) {
                cleaned.to_string()
            } else {
                return Err(PhontrolError::validation(
                    "invalid_key",
                    format!(
                        "Unknown key {key:?}. Use home, back, enter, recents, power, volup, voldown, tab, del, esc, or KEYCODE_*."
                    ),
                ));
            }
        };
        self.adb.shell_args(
            &self.device.serial,
            &["input", "keyevent", &keycode],
            10.0,
            true,
        )?;
        Ok(json!({ "key": cleaned, "keycode": keycode }))
    }

    // --- Clipboard-Free Unicode / Emoji AdbKeyboard Typing ---

    fn current_android_user(&self) -> String {
        let out = self
            .adb
            .shell_args(&self.device.serial, &["am", "get-current-user"], 5.0, false)
            .unwrap_or_default()
            .trim()
            .to_string();
        if !out.is_empty() && out.chars().all(|c| c.is_ascii_digit()) {
            out
        } else {
            "0".to_string()
        }
    }

    fn get_default_ime(&self, user: &str) -> String {
        self.adb
            .shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    user,
                    "get",
                    "secure",
                    "default_input_method",
                ],
                6.0,
                false,
            )
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn set_default_ime(&self, user: &str, ime_id: &str) -> Result<()> {
        let _ = self.adb.shell_args(
            &self.device.serial,
            &["ime", "enable", "--user", user, ime_id],
            6.0,
            false,
        );
        let _ = self.adb.shell_args(
            &self.device.serial,
            &["ime", "set", "--user", user, ime_id],
            6.0,
            false,
        );
        self.adb.shell_args(
            &self.device.serial,
            &[
                "settings",
                "--user",
                user,
                "put",
                "secure",
                "default_input_method",
                ime_id,
            ],
            6.0,
            true,
        )?;
        Ok(())
    }

    pub fn ime_installed(&self, user: &str) -> bool {
        let out = self
            .adb
            .shell_args(
                &self.device.serial,
                &["ime", "list", "-a", "-s", "--user", user],
                6.0,
                false,
            )
            .unwrap_or_default();
        out.lines().any(|l| l.trim() == U2_IME_ID)
    }

    fn one_shot_ime_broadcast(&self, action: &str, extras: &[(&str, &str)]) -> Result<()> {
        // Explicit target package restricts broadcast delivery strictly to AdbKeyboard's package.
        let mut args: Vec<&str> = vec![
            "am",
            "broadcast",
            "-a",
            action,
            "-p",
            "com.github.uiautomator2",
        ];
        for (k, v) in extras {
            args.push("--es");
            args.push(k);
            args.push(v);
        }
        let out = self
            .adb
            .shell_args(&self.device.serial, &args, 8.0, true)
            .map_err(|e| {
                PhontrolError::new(
                    "input_uncertain",
                    format!("IME broadcast {action} failed or timed out after dispatch (not retried): {e}"),
                )
            })?;
        let (code, data) = parse_broadcast_result(&out);
        if code != Some(-1) {
            return Err(PhontrolError::new(
                "input_uncertain",
                format!(
                    "IME broadcast {action} was not acknowledged (result={code:?}, data={data:?})."
                ),
            ));
        }
        Ok(())
    }

    pub fn restore_ime(&self) -> Result<Value> {
        let Some(backup) = self.store.load_ime() else {
            return Ok(json!({ "restored": false, "reason": "no_backup" }));
        };
        let user = backup
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .to_string();
        let prev_ime = backup
            .get("previous_ime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let current = self.get_default_ime(&user);
        if current.is_empty() {
            return Err(PhontrolError::new(
                "ime_restore_failed",
                "Could not read current default_input_method.",
            ));
        }
        if current != U2_IME_ID {
            self.store.clear_ime();
            return Ok(
                json!({ "restored": false, "reason": "user_changed_ime", "current_ime": current }),
            );
        }
        if !prev_ime.is_empty() && prev_ime != "null" {
            self.set_default_ime(&user, &prev_ime)?;
            let confirmed = self.get_default_ime(&user);
            if confirmed != prev_ime {
                return Err(PhontrolError::new(
                    "ime_restore_failed",
                    format!("Failed to restore IME to {prev_ime:?}; current is {confirmed:?}."),
                ));
            }
        } else {
            self.adb.shell_args(
                &self.device.serial,
                &["ime", "disable", "--user", &user, U2_IME_ID],
                6.0,
                true,
            )?;
            self.adb.shell_args(
                &self.device.serial,
                &[
                    "settings",
                    "--user",
                    &user,
                    "delete",
                    "secure",
                    "default_input_method",
                ],
                6.0,
                true,
            )?;
            let confirmed = self
                .adb
                .shell_args(
                    &self.device.serial,
                    &[
                        "settings",
                        "--user",
                        &user,
                        "get",
                        "secure",
                        "default_input_method",
                    ],
                    6.0,
                    true,
                )?
                .trim()
                .to_string();
            if confirmed.is_empty() || confirmed == U2_IME_ID {
                return Err(PhontrolError::new(
                    "ime_restore_failed",
                    format!("Failed to verify cleared default_input_method (got {confirmed:?})."),
                ));
            }
        }
        self.store.clear_ime();
        Ok(json!({ "restored": true, "previous_ime": prev_ime, "user": user }))
    }

    pub fn type_text(
        &self,
        text: &str,
        ref_str: Option<&str>,
        clear: bool,
        enter: bool,
        verify: bool,
        allow_ascii_fallback: bool,
    ) -> Result<Value> {
        let mut focused_coords: Option<(i32, i32)> = None;
        if let Some(r) = ref_str {
            let (x, y) = self.resolve_and_verify_ref(r, verify, false)?;
            let (xs, ys) = (x.to_string(), y.to_string());
            self.adb
                .shell_args(&self.device.serial, &["input", "tap", &xs, &ys], 10.0, true)?;
            focused_coords = Some((x, y));
            thread::sleep(Duration::from_millis(250));
        }

        let user = self.current_android_user();
        let prev_ime = self.get_default_ime(&user);
        if !prev_ime.is_empty() && prev_ime != U2_IME_ID && self.store.load_ime().is_none() {
            self.store.save_ime(&json!({
                "user": user,
                "previous_ime": prev_ime,
                "active_ime": U2_IME_ID,
            }))?;
        }

        if !self.ime_installed(&user) {
            let _ = self.restore_ime();
            if allow_ascii_fallback && is_printable_ascii(text) {
                if clear {
                    self.adb.shell_args(
                        &self.device.serial,
                        &["input", "keyevent", "KEYCODE_MOVE_END"],
                        6.0,
                        true,
                    )?;
                    self.adb.shell_args(
                        &self.device.serial,
                        &["input", "keyevent", "--longpress", "KEYCODE_DEL"],
                        6.0,
                        true,
                    )?;
                }
                let encoded = encode_adb_input_text(text);
                self.adb.shell_args(
                    &self.device.serial,
                    &["input", "text", &encoded],
                    10.0,
                    true,
                )?;
                if enter {
                    self.adb.shell_args(
                        &self.device.serial,
                        &["input", "keyevent", "KEYCODE_ENTER"],
                        6.0,
                        true,
                    )?;
                }
                return Ok(json!({
                    "method": "adb_ascii_fallback",
                    "chars": text.chars().count(),
                    "ref": ref_str,
                    "enter": enter,
                }));
            }
            return Err(PhontrolError::new(
                "ime_unavailable",
                format!(
                    "{U2_IME_ID} is not installed (run `phontrol setup` or pass --allow-ascii-fallback for ASCII)."
                ),
            ));
        }

        let primary_res: Result<()> = (|| {
            if self.get_default_ime(&user) != U2_IME_ID {
                self.set_default_ime(&user, U2_IME_ID)?;
                let dl = Instant::now() + Duration::from_secs(4);
                while Instant::now() < dl {
                    if self.get_default_ime(&user) == U2_IME_ID {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                if self.get_default_ime(&user) != U2_IME_ID {
                    return Err(PhontrolError::new(
                        "ime_setup_failed",
                        format!("Could not activate {U2_IME_ID}."),
                    ));
                }
                if focused_coords.is_none()
                    && let Ok(xml) = self.dump_hierarchy_xml(5.0)
                {
                    let (_, _, elems, _) = parse_hierarchy_xml(&xml);
                    if let Some(fe) = elems.iter().find(|e| {
                        e.states.iter().any(|s| s == "focused")
                            && e.states.iter().any(|s| s == "editable")
                            && !e.bounds.empty()
                    }) {
                        focused_coords = Some((fe.bounds.cx(), fe.bounds.cy()));
                    }
                }
                if let Some((fx, fy)) = focused_coords {
                    let (xs, ys) = (fx.to_string(), fy.to_string());
                    self.adb.shell_args(
                        &self.device.serial,
                        &["input", "tap", &xs, &ys],
                        10.0,
                        true,
                    )?;
                    thread::sleep(Duration::from_millis(350));
                }
            }
            if clear {
                self.one_shot_ime_broadcast("ADB_KEYBOARD_CLEAR_TEXT", &[])?;
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            self.one_shot_ime_broadcast("ADB_KEYBOARD_INPUT_TEXT", &[("text", &b64)])?;
            if enter {
                self.adb.shell_args(
                    &self.device.serial,
                    &["input", "keyevent", "KEYCODE_ENTER"],
                    6.0,
                    true,
                )?;
            }
            Ok(())
        })();

        let restore_res = self.restore_ime();
        primary_res?;
        if let Err(rerr) = restore_res {
            return Err(PhontrolError::new(
                "ime_restore_failed",
                format!(
                    "Text was typed, but IME restoration failed (run `phontrol ime restore`): {rerr}"
                ),
            ));
        }

        Ok(json!({
            "method": "adb_keyboard_b64",
            "chars": text.chars().count(),
            "ref": ref_str,
            "clear": clear,
            "enter": enter,
        }))
    }

    // --- App Lifecycle ---

    pub fn app_install(&self, apk_path: &Path, replace: bool, grant: bool) -> Result<Value> {
        if !apk_path.is_file() {
            return Err(PhontrolError::validation(
                "file_not_found",
                format!("APK not found: {}", apk_path.display()),
            ));
        }
        let mut args = vec!["install"];
        if replace {
            args.push("-r");
        }
        if grant {
            args.push("-g");
        }
        let s = apk_path.to_string_lossy();
        args.push(&s);
        let out = self
            .adb
            .run(&args, Some(&self.device.serial), 120.0, true)?
            .stdout
            .trim()
            .to_string();
        Ok(json!({ "apk": s, "output": out }))
    }

    pub fn app_uninstall(&self, pkg: &str) -> Result<Value> {
        validate_package_name(pkg)?;
        let out = self
            .adb
            .run(&["uninstall", pkg], Some(&self.device.serial), 30.0, true)?
            .stdout
            .trim()
            .to_string();
        Ok(json!({ "package": pkg, "output": out }))
    }

    pub fn app_launch(&self, pkg: &str) -> Result<Value> {
        validate_package_name(pkg)?;
        let resolved = self
            .adb
            .shell_args(
                &self.device.serial,
                &["cmd", "package", "resolve-activity", "--brief", pkg],
                10.0,
                false,
            )?
            .trim()
            .to_string();
        let component = resolved
            .lines()
            .rev()
            .find(|l| l.contains('/') && !l.starts_with("priority"))
            .map(|l| l.trim().to_string())
            .unwrap_or_default();
        let out = if !component.is_empty() {
            self.adb.shell_args(
                &self.device.serial,
                &["am", "start", "-n", &component],
                15.0,
                true,
            )?
        } else {
            self.adb.shell_args(
                &self.device.serial,
                &[
                    "monkey",
                    "-p",
                    pkg,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
                15.0,
                true,
            )?
        };
        Ok(json!({ "package": pkg, "component": component, "output": out.trim() }))
    }

    pub fn app_stop(&self, pkg: &str) -> Result<Value> {
        validate_package_name(pkg)?;
        self.adb
            .shell_args(&self.device.serial, &["am", "force-stop", pkg], 10.0, true)?;
        Ok(json!({ "package": pkg, "stopped": true }))
    }

    pub fn app_clear(&self, pkg: &str) -> Result<Value> {
        validate_package_name(pkg)?;
        let out = self
            .adb
            .shell_args(&self.device.serial, &["pm", "clear", pkg], 15.0, true)?
            .trim()
            .to_string();
        Ok(json!({ "package": pkg, "output": out }))
    }

    pub fn app_list(&self, third_party: bool) -> Result<Vec<String>> {
        let args: &[&str] = if third_party {
            &["pm", "list", "packages", "-3"]
        } else {
            &["pm", "list", "packages"]
        };
        let out = self.adb.shell_args(&self.device.serial, args, 15.0, true)?;
        let mut pkgs: Vec<String> = out
            .lines()
            .filter_map(|l| l.strip_prefix("package:").map(|s| s.trim().to_string()))
            .collect();
        pkgs.sort();
        Ok(pkgs)
    }

    // --- Annotated Shot & Template Matching ---

    #[allow(clippy::too_many_arguments)]
    pub fn capture_shot(
        &self,
        out_path: &Path,
        max_dim: u32,
        quality: u8,
        raw: bool,
        annotate: bool,
        use_ocr: bool,
        grid: bool,
        grid_step: u32,
        crop: Option<&str>,
    ) -> Result<ShotResult> {
        if raw && (annotate || grid || crop.is_some()) {
            return Err(PhontrolError::validation(
                "raw_incompatible",
                "--raw saves unmodified PNG bytes and cannot be combined with --crop, --grid, or --annotate.",
            ));
        }
        let mut elems_owned: Option<Vec<Element>> = None;
        if annotate {
            let screen_data = self.capture_screen(
                false,
                "default",
                if use_ocr { "on" } else { "off" },
                Some(120),
                Some(80),
                false,
                None,
            )?;
            let mut list = Vec::new();
            for key in ["elements", "ocr"] {
                if let Some(arr) = screen_data.get(key).and_then(Value::as_array) {
                    for item in arr {
                        let b = &item["bounds"];
                        let rect = Rect {
                            x: b["x"].as_i64().unwrap_or(0) as i32,
                            y: b["y"].as_i64().unwrap_or(0) as i32,
                            w: b["w"].as_i64().unwrap_or(0) as i32,
                            h: b["h"].as_i64().unwrap_or(0) as i32,
                        };
                        let states = item["states"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(ToString::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        list.push(Element {
                            role: item["role"].as_str().unwrap_or("").to_string(),
                            label: item["label"].as_str().unwrap_or("").to_string(),
                            bounds: rect,
                            states,
                            source: item["source"].as_str().unwrap_or("tree").to_string(),
                            path: String::new(),
                            resource_id: item["resource_id"].as_str().unwrap_or("").to_string(),
                            hint: String::new(),
                            password: false,
                            ref_id: item["ref"].as_str().unwrap_or("").to_string(),
                            dup_index: 0,
                        });
                    }
                }
            }
            elems_owned = Some(list);
        }
        take_screenshot(
            self.adb,
            &self.device.serial,
            out_path,
            max_dim,
            quality,
            raw,
            12.0,
            crop,
            grid,
            grid_step,
            elems_owned.as_deref(),
        )
    }

    pub fn find_image(
        &self,
        template_path: &Path,
        threshold: f64,
        crop: Option<&str>,
        scales: &[f64],
        tap: bool,
        long_ms: Option<u32>,
    ) -> Result<Value> {
        if let Some(ms) = long_ms
            && ms < 50
        {
            return Err(PhontrolError::validation(
                "invalid_duration",
                "--long must be >= 50 ms.",
            ));
        }
        if !template_path.is_file() {
            return Err(PhontrolError::validation(
                "file_not_found",
                format!("Template image not found: {}", template_path.display()),
            ));
        }
        let (img, _) = capture_pil_image(self.adb, &self.device.serial, 12.0)?;
        let mut res = find_template_in_image(&img, template_path, threshold, crop, scales)?;
        let found = res.get("found").and_then(Value::as_bool).unwrap_or(false);
        let mut tapped = false;
        if tap && found {
            let cx = res["center"][0].as_i64().unwrap_or(0).to_string();
            let cy = res["center"][1].as_i64().unwrap_or(0).to_string();
            if let Some(ms) = long_ms {
                let mss = ms.to_string();
                self.adb.shell_args(
                    &self.device.serial,
                    &["input", "swipe", &cx, &cy, &cx, &cy, &mss],
                    15.0,
                    true,
                )?;
            } else {
                self.adb.shell_args(
                    &self.device.serial,
                    &["input", "tap", &cx, &cy],
                    10.0,
                    true,
                )?;
            }
            tapped = true;
        }
        res["tapped"] = json!(tapped);
        Ok(res)
    }

    // --- Observable Wait ---

    #[allow(clippy::too_many_arguments)]
    pub fn wait_for(
        &self,
        text: Option<&str>,
        gone: Option<&str>,
        pkg: Option<&str>,
        settle: bool,
        stable_frame: bool,
        change: bool,
        crop: Option<&str>,
        use_ocr: bool,
        allow_blank: bool,
        samples: usize,
        threshold: f64,
        interval: f64,
        timeout: f64,
    ) -> Result<Value> {
        if text.is_none() && gone.is_none() && pkg.is_none() && !settle && !stable_frame && !change
        {
            return Err(PhontrolError::validation(
                "missing_predicate",
                "Specify at least one wait predicate: --text, --gone, --pkg, --settle, --stable-frame, or --change.",
            ));
        }
        if change && stable_frame {
            return Err(PhontrolError::validation(
                "conflicting_predicates",
                "--change and --stable-frame cannot be combined in the same wait.",
            ));
        }
        if let Some(p) = pkg {
            validate_package_name(p)?;
        }
        if samples < 1 {
            return Err(PhontrolError::validation(
                "invalid_samples",
                "--samples must be >= 1.",
            ));
        }
        if !timeout.is_finite() || !(0.01..=3600.0).contains(&timeout) {
            return Err(PhontrolError::validation(
                "invalid_timeout",
                "--timeout must be in 0.01..=3600 seconds.",
            ));
        }
        if !interval.is_finite() || !(0.005..=60.0).contains(&interval) {
            return Err(PhontrolError::validation(
                "invalid_interval",
                "--interval must be in 0.005..=60 seconds.",
            ));
        }
        if !threshold.is_finite() || threshold <= 0.0 {
            return Err(PhontrolError::validation(
                "invalid_threshold",
                "--threshold must be a positive finite number.",
            ));
        }
        if let Some(c) = crop {
            parse_crop_rect(c, 100_000, 100_000)?;
        }

        let started = Instant::now();
        let deadline = started + Duration::from_secs_f64(timeout.max(0.05));
        let required_streak = if settle || stable_frame { samples } else { 1 };
        let mut streak = 0usize;
        let mut prev_tree_sig: Option<Vec<String>> = None;
        let mut prev_frame: Option<image::DynamicImage> = None;
        let mut baseline_frame: Option<image::DynamicImage> = None;
        let mut last_state = json!({});

        if change {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64();
            if rem > 0.0 {
                let (mut f0, _) = capture_pil_image(self.adb, &self.device.serial, rem.min(8.0))?;
                if let Some(c) = crop {
                    let (x, y, w, h) = parse_crop_rect(c, f0.width(), f0.height())?;
                    f0 = f0.crop_imm(x, y, w, h);
                }
                if allow_blank || !is_blank_image(&f0) {
                    baseline_frame = Some(f0);
                }
            }
        }

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(PhontrolError::timeout(
                    format!(
                        "Wait timed out after {:.1}s.",
                        started.elapsed().as_secs_f64()
                    ),
                    Some(last_state),
                ));
            }
            let call_cap = deadline
                .saturating_duration_since(now)
                .as_secs_f64()
                .min(8.0);

            let poll_res: Result<Option<Value>> = (|| {
                let meta = self.adb.screen_meta(&self.device.serial, call_cap)?;
                last_state = json!({ "app_pkg": meta.app_pkg, "streak": streak });
                let mut predicates_ok = true;

                if let Some(p) = pkg
                    && meta.app_pkg != p
                {
                    predicates_ok = false;
                }

                let need_tree = text.is_some() || gone.is_some() || settle;
                let mut curr_tree_sig: Option<Vec<String>> = None;
                let mut searchable: Vec<String> = Vec::new();
                let mut got_any_source = false;

                if need_tree {
                    let rem = deadline
                        .saturating_duration_since(Instant::now())
                        .as_secs_f64();
                    if rem <= 0.0 {
                        return Ok(None);
                    }
                    let xml_raw = self.dump_hierarchy_xml(rem.min(8.0))?;
                    let (_, _, elems, pw_rects) = parse_hierarchy_xml(&xml_raw);
                    if !elems.is_empty() {
                        got_any_source = true;
                        for e in &elems {
                            if !e.label.is_empty() {
                                searchable.push(e.label.clone());
                            }
                        }
                        curr_tree_sig = Some(elems.iter().map(Element::render_line).collect());
                    } else if settle {
                        predicates_ok = false;
                        streak = 0;
                        prev_tree_sig = None;
                        last_state["last_error"] = json!("empty_ui_tree");
                    }

                    if use_ocr && (text.is_some() || gone.is_some()) {
                        let ocr_rem = deadline
                            .saturating_duration_since(Instant::now())
                            .as_secs_f64();
                        if ocr_rem <= 0.0 {
                            return Ok(None);
                        }
                        let (_, png_bytes) =
                            capture_pil_image(self.adb, &self.device.serial, ocr_rem.min(8.0))?;
                        let tmp =
                            tempfile::Builder::new()
                                .suffix(".png")
                                .tempfile()
                                .map_err(|e| {
                                    PhontrolError::new("io_error", format!("Temp file error: {e}"))
                                })?;
                        fs::write(tmp.path(), &png_bytes).map_err(|e| {
                            PhontrolError::new("io_error", format!("Temp write error: {e}"))
                        })?;
                        let boxes = run_ocr(tmp.path(), ocr_rem.min(8.0))?;
                        got_any_source = true;
                        for oe in ocr_boxes_to_elements(&boxes, &pw_rects) {
                            if !oe.label.is_empty() {
                                searchable.push(oe.label);
                            }
                        }
                    }

                    if !got_any_source && (text.is_some() || gone.is_some()) {
                        predicates_ok = false;
                        streak = 0;
                        prev_tree_sig = None;
                        last_state["last_error"] = json!("empty_ui_tree");
                    }
                }

                if predicates_ok && let Some(t) = text {
                    let needle = t.to_lowercase();
                    if !searchable
                        .iter()
                        .any(|s| s.to_lowercase().contains(&needle))
                    {
                        predicates_ok = false;
                    }
                }
                if predicates_ok && let Some(g) = gone {
                    let needle = g.to_lowercase();
                    if searchable
                        .iter()
                        .any(|s| s.to_lowercase().contains(&needle))
                    {
                        predicates_ok = false;
                    }
                }
                if predicates_ok && settle {
                    if prev_tree_sig.as_ref() != curr_tree_sig.as_ref() || prev_tree_sig.is_none() {
                        streak = 0;
                    }
                    prev_tree_sig = curr_tree_sig;
                }
                if predicates_ok && (stable_frame || change) {
                    let frem = deadline
                        .saturating_duration_since(Instant::now())
                        .as_secs_f64();
                    if frem <= 0.0 {
                        return Ok(None);
                    }
                    let (mut curr_frame, _) =
                        capture_pil_image(self.adb, &self.device.serial, frem.min(8.0))?;
                    if let Some(c) = crop {
                        let (x, y, w, h) =
                            parse_crop_rect(c, curr_frame.width(), curr_frame.height())?;
                        curr_frame = curr_frame.crop_imm(x, y, w, h);
                    }
                    if !allow_blank && is_blank_image(&curr_frame) {
                        predicates_ok = false;
                        streak = 0;
                        prev_frame = None;
                        last_state["last_error"] = json!("blank_frame");
                    } else if stable_frame {
                        if let Some(ref pf) = prev_frame {
                            let d = frame_mean_diff(pf, &curr_frame);
                            last_state["frame_diff"] = json!((d * 1000.0).round() / 1000.0);
                            if d >= threshold {
                                streak = 0;
                            }
                        } else {
                            streak = 0;
                        }
                        prev_frame = Some(curr_frame);
                    } else if change {
                        if let Some(ref bf) = baseline_frame {
                            let d = frame_mean_diff(bf, &curr_frame);
                            last_state["frame_diff"] = json!((d * 1000.0).round() / 1000.0);
                            if d < threshold {
                                predicates_ok = false;
                            }
                        } else {
                            baseline_frame = Some(curr_frame);
                            predicates_ok = false;
                            last_state["frame_diff"] = json!(0.0);
                        }
                    }
                }

                if Instant::now() > deadline {
                    return Err(PhontrolError::timeout(
                        format!(
                            "Wait timed out after {:.1}s.",
                            started.elapsed().as_secs_f64()
                        ),
                        Some(last_state.clone()),
                    ));
                }

                if predicates_ok {
                    streak += 1;
                    if streak >= required_streak {
                        return Ok(Some(json!({
                            "matched": true,
                            "elapsed_sec": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                            "samples": streak,
                            "app_pkg": meta.app_pkg,
                        })));
                    }
                } else {
                    streak = 0;
                }
                Ok(None)
            })();

            match poll_res {
                Ok(Some(matched)) => return Ok(matched),
                Ok(None) => {}
                Err(err)
                    if err.exit_code == crate::errors::EXIT_USAGE
                        || err.exit_code == crate::errors::EXIT_TIMEOUT =>
                {
                    return Err(err);
                }
                Err(err) => {
                    streak = 0;
                    prev_tree_sig = None;
                    prev_frame = None;
                    last_state["last_error"] = json!(err.code);
                }
            }

            let rem = deadline.saturating_duration_since(Instant::now());
            let sleep_for = Duration::from_secs_f64(interval.max(0.01)).min(rem);
            if !sleep_for.is_zero() {
                thread::sleep(sleep_for);
            }
        }
    }
}

#[allow(dead_code)]
fn _unused_hashset_marker(_: HashSet<String>) {}
