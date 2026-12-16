use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::ImageFormat;
use serde_json::{Value, json};

use crate::driver::{SPARSE_TREE_OCR_THRESHOLD, Target, parse_target};
use crate::errors::{PhontrolError, Result};
use crate::ios::daemon::IosDaemonClient;
use crate::ios::sim::{
    sim_app_install, sim_app_launch, sim_app_stop, sim_app_uninstall, sim_clipboard_get,
    sim_clipboard_set, sim_list_apps, sim_open_uri, sim_push_media, sim_screenshot_png,
};
use crate::ios::wda::{HttpWdaClient, parse_wda_source_xml};
use crate::ios::{DevicePlatform, IosDeviceInfo};
use crate::media::{frame_mean_diff, is_blank_image};
use crate::ocr::run_ocr;
use crate::screen::{
    Element, ScreenSnapshot, assign_refs, compute_diff_lines, compute_view_lines,
    is_interactive_element, ocr_boxes_to_elements, render_full_text,
};
use crate::state::{DeviceStateStore, SessionBaseline};
use crate::vision::{draw_annotations, draw_grid_overlay, find_template_in_image, parse_crop_rect};

/// Unified high-level driver for both physical iPhones (iOS 27+ CoreDevice /
/// iOS 17–26 WDA via warm daemon) and macOS iOS Simulators (`simctl` + optional WDA).
#[derive(Clone)]
pub struct IosDriver {
    pub info: IosDeviceInfo,
    pub store: DeviceStateStore,
    pub state_dir: std::path::PathBuf,
}

impl IosDriver {
    pub fn new(info: IosDeviceInfo, state_dir: std::path::PathBuf) -> Result<Self> {
        let store = DeviceStateStore::new(state_dir.clone(), &info.device_key)?;
        Ok(Self {
            info,
            store,
            state_dir,
        })
    }

    pub fn serial(&self) -> &str {
        &self.info.udid
    }

    fn call_daemon(&self, method: &str, params: &Value, timeout_sec: f64) -> Result<Value> {
        IosDaemonClient::ensure_and_call(
            &self.info.udid,
            &self.state_dir,
            method,
            params,
            timeout_sec,
        )
    }

    pub fn capture_png(&self) -> Result<Vec<u8>> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_screenshot_png(&self.info.udid),
            DevicePlatform::Ios => {
                let res = self.call_daemon("screenshot", &json!({}), 20.0)?;
                let b64 = res["png_b64"].as_str().ok_or_else(|| {
                    PhontrolError::device("screenshot_failed", "iOS daemon returned no png_b64")
                })?;
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| {
                        PhontrolError::device("screenshot_failed", format!("Invalid png_b64: {e}"))
                    })
            }
            DevicePlatform::Android => Err(PhontrolError::device(
                "wrong_backend",
                "IosDriver called on Android device",
            )),
        }
    }

    pub fn capture_image(&self) -> Result<image::DynamicImage> {
        let png = self.capture_png()?;
        image::load_from_memory(&png).map_err(|e| {
            PhontrolError::device("screenshot_failed", format!("Failed decoding iOS PNG: {e}"))
        })
    }

    /// Observe raw UI elements, foreground bundle ID, display size, and tree source.
    fn observe_raw(&self) -> Result<(Vec<Element>, String, i32, i32, String)> {
        match self.info.platform {
            DevicePlatform::Ios => {
                let res = self.call_daemon("observe", &json!({}), 25.0)?;
                let els: Vec<Element> =
                    serde_json::from_value(res["elements"].clone()).unwrap_or_default();
                let app_pkg = res["app_pkg"].as_str().unwrap_or("").to_string();
                let w = res["width"].as_i64().unwrap_or(1179) as i32;
                let h = res["height"].as_i64().unwrap_or(2556) as i32;
                let src = res["source"].as_str().unwrap_or("ios").to_string();
                Ok((els, app_pkg, w, h, src))
            }
            DevicePlatform::IosSim => {
                let img = self.capture_image()?;
                let w = img.width() as i32;
                let h = img.height() as i32;
                let wda = HttpWdaClient::default_local(4.0);
                if wda.is_reachable()
                    && let Ok(xml) = wda.source()
                {
                    let (pw, ph) = wda.window_size_points().unwrap_or((w / 3, h / 3));
                    let sx = if pw > 0 { w as f64 / pw as f64 } else { 3.0 };
                    let sy = if ph > 0 { h as f64 / ph as f64 } else { 3.0 };
                    if let Ok((els, mut bundle)) = parse_wda_source_xml(&xml, sx, sy, w, h) {
                        if bundle.is_empty()
                            && let Ok((b, _)) = wda.active_app_info()
                        {
                            bundle = b;
                        }
                        return Ok((els, bundle, w, h, "sim_wda".to_string()));
                    }
                }
                // Without WDA running on the Simulator, return an empty tree so `--ocr-auto`
                // can automatically provide Apple Vision OCR elements!
                Ok((Vec::new(), String::new(), w, h, "simctl_no_wda".to_string()))
            }
            DevicePlatform::Android => Err(PhontrolError::device(
                "wrong_backend",
                "IosDriver called on Android device",
            )),
        }
    }

    pub fn status(&self) -> Result<Value> {
        let (_, app_pkg, w, h, source) = self.observe_raw().unwrap_or_else(|_| {
            let (w, h) = self
                .capture_image()
                .map(|i| (i.width() as i32, i.height() as i32))
                .unwrap_or((0, 0));
            (
                Vec::new(),
                String::new(),
                w,
                h,
                "screenshot_only".to_string(),
            )
        });
        Ok(json!({
            "device": {
                "serial": self.info.udid,
                "platform": self.info.platform.as_str(),
                "device_key": self.info.device_key,
                "model": self.info.model,
                "name": self.info.name,
                "os_version": self.info.os_version,
                "backend": source,
            },
            "display": {
                "width": w,
                "height": h,
                "rotation": 0,
                "app_pkg": app_pkg,
                "awake": true,
                "locked": self.info.locked.unwrap_or(false),
                "lock_known": self.info.lock_known,
            }
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn capture_screen(
        &self,
        diff: bool,
        session: &str,
        ocr_mode: &str,
        max_elements: Option<usize>,
        interactive_only: bool,
    ) -> Result<Value> {
        let (raw_els, app_pkg, width, height, source) = self.observe_raw()?;
        let mut refs_state = self.store.load_refs()?;
        refs_state.generation += 1;
        let generation = refs_state.generation;
        let epoch = refs_state.epoch;
        let mut elements = raw_els;
        let password_rects: Vec<crate::screen::Rect> = elements
            .iter()
            .filter(|e| e.password)
            .map(|e| e.bounds)
            .collect();
        refs_state.next_ref = assign_refs(
            &mut elements,
            &app_pkg,
            0,
            epoch,
            generation,
            refs_state.next_ref,
            &mut refs_state.ref_map,
        );
        for e in &elements {
            if !e.ref_id.is_empty() {
                refs_state.ref_details.insert(
                    e.ref_id.clone(),
                    crate::state::RefDetail {
                        device_key: self.info.device_key.clone(),
                        epoch,
                        generation,
                        app_pkg: app_pkg.clone(),
                        focus_window: String::new(),
                        rotation: 0,
                        role: e.role.clone(),
                        label: e.label.clone(),
                        resource_id: e.resource_id.clone(),
                        path: e.path.clone(),
                        dup_index: e.dup_index,
                        dup_count: 1,
                        bounds: e.bounds,
                        identity_key: e.identity_key(&app_pkg, 0),
                    },
                );
            }
        }

        let mut ocr_elems: Vec<Element> = Vec::new();
        let should_ocr = match ocr_mode {
            "on" => true,
            "auto" => elements.len() < SPARSE_TREE_OCR_THRESHOLD,
            _ => false,
        };
        if should_ocr && let Ok(img) = self.capture_image() {
            let tmp = tempfile::Builder::new().suffix(".png").tempfile().ok();
            if let Some(tf) = tmp
                && img.save_with_format(tf.path(), ImageFormat::Png).is_ok()
                && let Ok(boxes) = run_ocr(tf.path(), 15.0)
            {
                ocr_elems = ocr_boxes_to_elements(&boxes, &password_rects);
            }
        }

        let filtered: Vec<Element> = if interactive_only {
            elements
                .iter()
                .filter(|e| is_interactive_element(e))
                .cloned()
                .collect()
        } else {
            elements.clone()
        };
        let total_elements = filtered.len();

        let snap = ScreenSnapshot {
            width,
            height,
            app_pkg: app_pkg.clone(),
            focus_window: String::new(),
            rotation: 0,
            awake: true,
            locked: self.info.locked.unwrap_or(false),
            elements: filtered,
            ocr_elements: if interactive_only {
                Vec::new()
            } else {
                ocr_elems
            },
            capture_uncertain: false,
        };

        let (shown_tree, shown_ocr, tree_trunc, ocr_trunc) =
            compute_view_lines(&snap, max_elements, Some(80));
        let truncated = tree_trunc || ocr_trunc;
        let prev = refs_state.sessions.get(session).cloned();
        let prev_for_diff = prev
            .as_ref()
            .filter(|b| b.interactive_only == interactive_only);

        let (mode, diff_lines) = if diff {
            compute_diff_lines(
                prev_for_diff,
                &snap,
                epoch,
                &shown_tree,
                &shown_ocr,
                should_ocr,
                max_elements,
                truncated,
            )
        } else {
            ("full".to_string(), Vec::new())
        };
        let rendered = match mode.as_str() {
            "no_change" => format!("no change (gen={generation} app={app_pkg})"),
            "diff" => {
                let mut out = format!("diff gen={generation} app={app_pkg}\n");
                out.push_str(&diff_lines.join("\n"));
                out
            }
            _ => render_full_text(
                &snap,
                generation,
                &shown_tree,
                &shown_ocr,
                tree_trunc,
                ocr_trunc,
            ),
        };

        let mut tree_lines = std::collections::BTreeMap::new();
        for e in &shown_tree {
            if !e.ref_id.is_empty() {
                tree_lines.insert(e.ref_id.clone(), e.render_line());
            }
        }
        let ocr_lines: Vec<String> = shown_ocr.iter().map(Element::render_line).collect();

        refs_state.sessions.insert(
            session.to_string(),
            SessionBaseline {
                epoch,
                generation,
                app_pkg: snap.app_pkg.clone(),
                rotation: 0,
                width,
                height,
                locked: snap.locked,
                ocr_enabled: should_ocr,
                max_elements,
                truncated,
                interactive_only,
                tree_lines,
                ocr_lines,
            },
        );
        self.store.save_refs(&refs_state)?;

        Ok(json!({
            "mode": mode,
            "platform": self.info.platform.as_str(),
            "source": source,
            "epoch": epoch,
            "gen": generation,
            "width": width,
            "height": height,
            "app_pkg": app_pkg,
            "locked": snap.locked,
            "interactive_only": interactive_only,
            "total_elements": total_elements,
            "truncated": truncated,
            "elements": shown_tree,
            "ocr": shown_ocr,
            "rendered": rendered,
        }))
    }

    fn resolve_target_coords(&self, target_str: &str) -> Result<(i32, i32)> {
        match parse_target(target_str)? {
            Target::Coord(x, y) => Ok((x, y)),
            Target::Ref(ref_id) => {
                let refs = self.store.load_refs()?;
                let detail = refs.ref_details.get(&ref_id).ok_or_else(|| {
                    PhontrolError::stale_ref(format!(
                        "Ref {ref_id:?} not found; run `phontrol screen` to refresh."
                    ))
                })?;
                if detail.epoch != refs.epoch {
                    return Err(PhontrolError::stale_ref(format!(
                        "Ref {ref_id:?} belongs to an older epoch; run `phontrol screen`."
                    )));
                }
                Ok((detail.bounds.cx(), detail.bounds.cy()))
            }
        }
    }

    pub fn tap_raw(&self, x: i32, y: i32) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::Ios => self.call_daemon("tap", &json!({ "x": x, "y": y }), 20.0),
            DevicePlatform::IosSim => {
                let wda = HttpWdaClient::default_local(6.0);
                let img = self.capture_image()?;
                let (pw, ph) = wda
                    .window_size_points()
                    .unwrap_or((img.width() as i32 / 3, img.height() as i32 / 3));
                let px = (x as f64) * (pw as f64) / (img.width().max(1) as f64);
                let py = (y as f64) * (ph as f64) / (img.height().max(1) as f64);
                wda.tap_points(px, py)?;
                Ok(json!({ "tapped": [x, y] }))
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn tap(&self, target: &str, long_ms: Option<u32>, double_tap: bool) -> Result<Value> {
        let (x, y) = self.resolve_target_coords(target)?;
        if let Some(ms) = long_ms {
            return self.hold_raw(x, y, ms);
        }
        self.tap_raw(x, y)?;
        if double_tap {
            std::thread::sleep(Duration::from_millis(80));
            self.tap_raw(x, y)?;
        }
        Ok(json!({ "target": target, "x": x, "y": y, "double": double_tap }))
    }

    pub fn hold_raw(&self, x: i32, y: i32, duration_ms: u32) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::Ios => self.call_daemon(
                "long_press",
                &json!({ "x": x, "y": y, "duration_ms": duration_ms }),
                20.0 + (duration_ms as f64 / 1000.0),
            ),
            DevicePlatform::IosSim => {
                let wda = HttpWdaClient::default_local(8.0);
                let img = self.capture_image()?;
                let (pw, ph) = wda
                    .window_size_points()
                    .unwrap_or((img.width() as i32 / 3, img.height() as i32 / 3));
                let px = (x as f64) * (pw as f64) / (img.width().max(1) as f64);
                let py = (y as f64) * (ph as f64) / (img.height().max(1) as f64);
                wda.hold_points(px, py, duration_ms)?;
                Ok(json!({ "held": [x, y], "duration_ms": duration_ms }))
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn swipe_raw(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u32) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::Ios => self.call_daemon(
                "swipe",
                &json!({ "x1": x1, "y1": y1, "x2": x2, "y2": y2, "duration_ms": duration_ms }),
                20.0,
            ),
            DevicePlatform::IosSim => {
                let wda = HttpWdaClient::default_local(8.0);
                let img = self.capture_image()?;
                let (pw, ph) = wda
                    .window_size_points()
                    .unwrap_or((img.width() as i32 / 3, img.height() as i32 / 3));
                let sx = (pw as f64) / (img.width().max(1) as f64);
                let sy = (ph as f64) / (img.height().max(1) as f64);
                wda.swipe_points(
                    x1 as f64 * sx,
                    y1 as f64 * sy,
                    x2 as f64 * sx,
                    y2 as f64 * sy,
                    duration_ms,
                )?;
                Ok(json!({ "swiped": [x1, y1, x2, y2], "duration_ms": duration_ms }))
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn scroll(&self, direction: &str, distance: f64) -> Result<Value> {
        let (_, _, w, h, _) =
            self.observe_raw()
                .unwrap_or((Vec::new(), String::new(), 1179, 2556, String::new()));
        let frac = distance.clamp(0.1, 0.9);
        let cx = w / 2;
        let cy = h / 2;
        let dy = ((h as f64) * frac / 2.0) as i32;
        let dx = ((w as f64) * frac / 2.0) as i32;
        let (x1, y1, x2, y2) = match direction {
            "down" => (cx, cy + dy, cx, cy - dy),
            "up" => (cx, cy - dy, cx, cy + dy),
            "right" => (cx + dx, cy, cx - dx, cy),
            "left" => (cx - dx, cy, cx + dx, cy),
            other => {
                return Err(PhontrolError::validation(
                    "invalid_direction",
                    format!("Invalid scroll direction {other:?}; use down, up, left, or right."),
                ));
            }
        };
        self.swipe_raw(x1, y1, x2, y2, 320)
    }

    pub fn key(&self, name: &str) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::Ios => self.call_daemon("key", &json!({ "name": name }), 15.0),
            DevicePlatform::IosSim => {
                let wda = HttpWdaClient::default_local(6.0);
                match name.trim().to_ascii_lowercase().as_str() {
                    "home" => wda.press_button("home")?,
                    "volup" => wda.press_button("volumeUp")?,
                    "voldown" => wda.press_button("volumeDown")?,
                    "enter" => wda.send_keys("\n")?,
                    "del" => wda.send_keys("\u{0008}")?,
                    "back" => {
                        let _ = self.scroll("left", 0.6)?;
                    }
                    other => {
                        return Err(PhontrolError::validation(
                            "unsupported_ios_key",
                            format!("Unsupported iOS Simulator key {other:?}."),
                        ));
                    }
                }
                Ok(json!({ "key": name }))
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn type_text(
        &self,
        text: &str,
        target_ref: Option<&str>,
        clear: bool,
        enter: bool,
    ) -> Result<Value> {
        if let Some(r) = target_ref {
            let _ = self.tap(r, None, false)?;
            std::thread::sleep(Duration::from_millis(120));
        }
        match self.info.platform {
            DevicePlatform::Ios => self.call_daemon(
                "type_text",
                &json!({ "text": text, "clear": clear, "enter": enter }),
                20.0,
            ),
            DevicePlatform::IosSim => {
                let wda = HttpWdaClient::default_local(8.0);
                let payload = if enter {
                    format!("{text}\n")
                } else {
                    text.to_string()
                };
                wda.send_keys(&payload)?;
                Ok(json!({ "typed": text.chars().count(), "method": "sim_wda_keys" }))
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn find_text(
        &self,
        query: &str,
        exact: bool,
        ocr_mode: &str,
        max_matches: usize,
    ) -> Result<Value> {
        let q_low = query.trim().to_lowercase();
        if q_low.is_empty() {
            return Err(PhontrolError::validation(
                "empty_query",
                "Query cannot be empty.",
            ));
        }
        let scr = self.capture_screen(false, "default", ocr_mode, None, false)?;
        let mut matches = Vec::new();
        let all_nodes: Vec<Element> =
            serde_json::from_value::<Vec<Element>>(scr["elements"].clone())
                .unwrap_or_default()
                .into_iter()
                .chain(
                    serde_json::from_value::<Vec<Element>>(scr["ocr"].clone()).unwrap_or_default(),
                )
                .collect();
        for el in all_nodes {
            if el.matches_query(&q_low, exact) {
                let (cx, cy) = (el.bounds.cx(), el.bounds.cy());
                matches.push(json!({
                    "ref": el.ref_id,
                    "role": el.role,
                    "label": el.label,
                    "x": cx,
                    "y": cy,
                    "enabled": !el.states.iter().any(|s| s == "disabled"),
                }));
            }
        }
        let total = matches.len();
        let truncated = total > max_matches;
        matches.truncate(max_matches);
        Ok(json!({
            "query": query,
            "found": !matches.is_empty(),
            "count": matches.len(),
            "total_matches": total,
            "truncated": truncated,
            "matches": matches,
        }))
    }

    pub fn tap_text(
        &self,
        query: &str,
        exact: bool,
        ocr_mode: &str,
        index: Option<usize>,
        long_ms: Option<u32>,
        double_tap: bool,
    ) -> Result<Value> {
        let found = self.find_text(query, exact, ocr_mode, 50)?;
        let matches = found["matches"].as_array().cloned().unwrap_or_default();
        if matches.is_empty() {
            return Err(PhontrolError::new(
                "text_not_found",
                format!("No element matching {query:?} on iOS screen."),
            ));
        }
        let chosen = if let Some(idx) = index {
            matches.get(idx).ok_or_else(|| {
                PhontrolError::validation(
                    "index_out_of_range",
                    format!(
                        "Match index {idx} out of range ({} matches).",
                        matches.len()
                    ),
                )
            })?
        } else if matches.len() > 1 {
            return Err(PhontrolError::new(
                "ambiguous_text",
                format!(
                    "{} elements matched {query:?}; pass --index 0..{} or --exact.",
                    matches.len(),
                    matches.len() - 1
                ),
            ));
        } else {
            &matches[0]
        };
        let x = chosen["x"].as_i64().unwrap_or(0) as i32;
        let y = chosen["y"].as_i64().unwrap_or(0) as i32;
        if let Some(ms) = long_ms {
            self.hold_raw(x, y, ms)?;
        } else {
            self.tap_raw(x, y)?;
            if double_tap {
                std::thread::sleep(Duration::from_millis(80));
                self.tap_raw(x, y)?;
            }
        }
        Ok(json!({ "query": query, "x": x, "y": y, "matched": chosen }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn scroll_to(
        &self,
        query: &str,
        direction: &str,
        max_scrolls: usize,
        distance: f64,
        exact: bool,
        ocr: bool,
        tap: bool,
    ) -> Result<Value> {
        let ocr_mode = if ocr { "on" } else { "off" };
        for attempt in 0..=max_scrolls {
            let found = self.find_text(query, exact, ocr_mode, 20)?;
            if found["found"].as_bool() == Some(true) {
                let m0 = &found["matches"][0];
                let mut tapped = false;
                if tap {
                    let x = m0["x"].as_i64().unwrap_or(0) as i32;
                    let y = m0["y"].as_i64().unwrap_or(0) as i32;
                    self.tap_raw(x, y)?;
                    tapped = true;
                }
                return Ok(json!({
                    "found": true,
                    "scrolls": attempt,
                    "tapped": tapped,
                    "match": m0,
                }));
            }
            if attempt < max_scrolls {
                self.scroll(direction, distance)?;
                std::thread::sleep(Duration::from_millis(350));
            }
        }
        Err(PhontrolError::new(
            "text_not_found",
            format!("Text {query:?} not found after {max_scrolls} scrolls."),
        ))
    }

    pub fn assert_state(
        &self,
        texts: &[String],
        gones: &[String],
        pkg: Option<&str>,
        not_pkg: Option<&str>,
        unlocked: bool,
        ocr: bool,
    ) -> Result<Value> {
        let ocr_mode = if ocr { "on" } else { "off" };
        let scr = self.capture_screen(false, "default", ocr_mode, None, false)?;
        let cur_pkg = scr["app_pkg"].as_str().unwrap_or("");
        let mut failures = Vec::new();
        if unlocked && scr["locked"].as_bool() != Some(false) {
            failures.push("device is locked".to_string());
        }
        if let Some(p) = pkg
            && cur_pkg != p
        {
            failures.push(format!("expected app {p:?}, got {cur_pkg:?}"));
        }
        if let Some(np) = not_pkg
            && cur_pkg == np
        {
            failures.push(format!("foreground app is still {np:?}"));
        }
        let hay = scr["rendered"].as_str().unwrap_or("").to_lowercase();
        for t in texts {
            if !hay.contains(&t.trim().to_lowercase()) {
                failures.push(format!("missing text {t:?}"));
            }
        }
        for g in gones {
            if hay.contains(&g.trim().to_lowercase()) {
                failures.push(format!("text still visible {g:?}"));
            }
        }
        if !failures.is_empty() {
            return Err(PhontrolError::validation(
                "assertion_failed",
                format!("Assertion failed: {}", failures.join("; ")),
            )
            .with_data(json!({ "passed": false, "failures": failures, "app_pkg": cur_pkg })));
        }
        Ok(json!({ "passed": true, "app_pkg": cur_pkg, "failures": [] }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn shot(
        &self,
        out_path: &Path,
        max_dim: u32,
        quality: u8,
        raw: bool,
        annotate: bool,
        grid: bool,
        grid_step: u32,
        crop: Option<&str>,
    ) -> Result<Value> {
        let mut img = self.capture_image()?;
        let mut origin = (0u32, 0u32);
        if let Some(c) = crop {
            let (cx, cy, cw, ch) = parse_crop_rect(c, img.width(), img.height())?;
            origin = (cx, cy);
            img = img.crop_imm(cx, cy, cw, ch);
        }
        let mut scale = 1.0f64;
        if !raw && max_dim > 0 {
            let (w, h) = (img.width(), img.height());
            if w > max_dim || h > max_dim {
                let resized = img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
                scale = resized.width() as f64 / w.max(1) as f64;
                img = resized;
            }
        }
        if annotate {
            let scr = self.capture_screen(false, "default", "off", None, false)?;
            let els: Vec<Element> =
                serde_json::from_value(scr["elements"].clone()).unwrap_or_default();
            let (annotated, _) = draw_annotations(&img, &els, scale, origin);
            img = annotated;
        }
        if grid {
            img = draw_grid_overlay(&img, grid_step.max(50), scale, origin)?;
        }
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let ext = out_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        if ext == "jpg" || ext == "jpeg" {
            let mut f = std::fs::File::create(out_path).map_err(|e| {
                PhontrolError::new(
                    "io_error",
                    format!("Failed creating {}: {e}", out_path.display()),
                )
            })?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, quality);
            enc.encode_image(&img)
                .map_err(|e| PhontrolError::new("io_error", format!("JPEG encode failed: {e}")))?;
        } else {
            img.save_with_format(out_path, ImageFormat::Png)
                .map_err(|e| PhontrolError::new("io_error", format!("PNG save failed: {e}")))?;
        }
        Ok(json!({
            "path": out_path.to_string_lossy(),
            "width": img.width(),
            "height": img.height(),
            "platform": self.info.platform.as_str(),
        }))
    }

    pub fn find_image(
        &self,
        template_path: &Path,
        threshold: f64,
        crop: Option<&str>,
        scales: &[f64],
        tap: bool,
    ) -> Result<Value> {
        let img = self.capture_image()?;
        let found = find_template_in_image(&img, template_path, threshold, crop, scales)?;
        if found["found"].as_bool() == Some(true) && tap {
            let x = found["x"].as_i64().unwrap_or(0) as i32;
            let y = found["y"].as_i64().unwrap_or(0) as i32;
            self.tap_raw(x, y)?;
        }
        Ok(found)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wait_for(
        &self,
        text: Option<&str>,
        any_text: &[String],
        gone: Option<&str>,
        pkg: Option<&str>,
        not_pkg: Option<&str>,
        change: bool,
        stable_frame: bool,
        ocr: bool,
        timeout_sec: f64,
        interval_sec: f64,
    ) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(0.2, 600.0));
        let interval = Duration::from_secs_f64(interval_sec.clamp(0.1, 10.0));
        let ocr_mode = if ocr { "on" } else { "off" };
        let baseline = if change || stable_frame {
            Some(self.capture_image()?)
        } else {
            None
        };
        let mut prev_frame = baseline.clone();
        let mut stable_streak = 0usize;

        while Instant::now() < deadline {
            if change {
                let cur = self.capture_image()?;
                if let Some(ref base) = baseline
                    && frame_mean_diff(base, &cur) >= 1.5
                {
                    return Ok(json!({ "matched": "change" }));
                }
            } else if stable_frame {
                let cur = self.capture_image()?;
                if !is_blank_image(&cur)
                    && let Some(ref prev) = prev_frame
                    && frame_mean_diff(prev, &cur) <= 1.5
                {
                    stable_streak += 1;
                    if stable_streak >= 2 {
                        return Ok(json!({ "matched": "stable_frame" }));
                    }
                } else {
                    stable_streak = 0;
                }
                prev_frame = Some(cur);
            } else {
                let scr = self.capture_screen(false, "default", ocr_mode, None, false)?;
                let cur_pkg = scr["app_pkg"].as_str().unwrap_or("");
                let hay = scr["rendered"].as_str().unwrap_or("").to_lowercase();
                let mut ok = true;
                let mut matched_text: Option<String> = None;
                if let Some(p) = pkg
                    && cur_pkg != p
                {
                    ok = false;
                }
                if let Some(np) = not_pkg
                    && cur_pkg == np
                {
                    ok = false;
                }
                if let Some(t) = text
                    && !hay.contains(&t.trim().to_lowercase())
                {
                    ok = false;
                }
                if !any_text.is_empty() {
                    if let Some(hit) = any_text
                        .iter()
                        .find(|s| hay.contains(&s.trim().to_lowercase()))
                    {
                        matched_text = Some(hit.clone());
                    } else {
                        ok = false;
                    }
                }
                if let Some(g) = gone
                    && hay.contains(&g.trim().to_lowercase())
                {
                    ok = false;
                }
                if ok {
                    return Ok(json!({
                        "matched": true,
                        "app_pkg": cur_pkg,
                        "matched_text": matched_text,
                    }));
                }
            }
            std::thread::sleep(interval);
        }
        Err(PhontrolError::timeout(
            format!("Timed out after {timeout_sec:.1}s waiting on iOS device."),
            None,
        ))
    }

    pub fn app_list(&self, user_only: bool) -> Result<Vec<String>> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_list_apps(&self.info.udid),
            DevicePlatform::Ios => {
                let res = self.call_daemon("app_list", &json!({ "user_only": user_only }), 20.0)?;
                Ok(res["apps"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default())
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn app_launch(&self, bundle_id: &str) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_app_launch(&self.info.udid, bundle_id),
            DevicePlatform::Ios => {
                self.call_daemon("app_launch", &json!({ "bundle_id": bundle_id }), 20.0)
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn app_stop(&self, bundle_id: &str) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_app_stop(&self.info.udid, bundle_id),
            DevicePlatform::Ios => {
                self.call_daemon("app_stop", &json!({ "bundle_id": bundle_id }), 20.0)
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn app_install(&self, path: &Path) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_app_install(&self.info.udid, path),
            DevicePlatform::Ios => Err(PhontrolError::device(
                "unsupported_on_ios",
                "Installing signed .ipa packages onto physical iPhones requires Xcode / `xcrun devicectl device install app`.",
            )),
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn app_uninstall(&self, bundle_id: &str) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_app_uninstall(&self.info.udid, bundle_id),
            DevicePlatform::Ios => Err(PhontrolError::device(
                "unsupported_on_ios",
                "Use `xcrun devicectl device uninstall app` or remove the app on physical iOS devices.",
            )),
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn open_uri(&self, uri: &str, bundle_id: Option<&str>) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_open_uri(&self.info.udid, uri),
            DevicePlatform::Ios => self.call_daemon(
                "open_uri",
                &json!({ "uri": uri, "bundle_id": bundle_id }),
                20.0,
            ),
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn clipboard_get(&self) -> Result<String> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_clipboard_get(&self.info.udid),
            DevicePlatform::Ios => {
                let res = self.call_daemon("clipboard_get", &json!({}), 15.0)?;
                Ok(res["text"].as_str().unwrap_or("").to_string())
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn clipboard_set(&self, text: &str) -> Result<()> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_clipboard_set(&self.info.udid, text),
            DevicePlatform::Ios => {
                let _ = self.call_daemon("clipboard_set", &json!({ "text": text }), 15.0)?;
                Ok(())
            }
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn push_media(&self, local_path: &Path) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => sim_push_media(&self.info.udid, local_path),
            DevicePlatform::Ios => Err(PhontrolError::device(
                "unsupported_on_ios",
                "Direct file push to physical iPhone Photos is not exposed via CoreDevice without an app container; use AirDrop or iOS Simulator `push`.",
            )),
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn battery(&self) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => {
                Ok(json!({ "level": 100, "charging": true, "platform": "ios-sim" }))
            }
            DevicePlatform::Ios => self.call_daemon("battery", &json!({}), 15.0),
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn net_status(&self) -> Result<Value> {
        match self.info.platform {
            DevicePlatform::IosSim => {
                // Simulator shares the macOS host network stack; inspect active VPN via `scutil --nc list`.
                #[cfg(target_os = "macos")]
                let (vpn_active, vpn_session) = {
                    let mut active = false;
                    let mut session: Option<String> = None;
                    if let Ok(out) = std::process::Command::new("scutil")
                        .args(["--nc", "list"])
                        .stdin(std::process::Stdio::null())
                        .output()
                        && out.status.success()
                    {
                        let raw = String::from_utf8_lossy(&out.stdout);
                        for line in raw.lines() {
                            if line.contains("(Connected)") {
                                active = true;
                                if let Some(q1) = line.find('"')
                                    && let Some(q2) = line[q1 + 1..].find('"')
                                {
                                    let name = line[q1 + 1..q1 + 1 + q2].trim();
                                    if !name.is_empty() {
                                        session = Some(name.to_string());
                                    }
                                }
                                break;
                            }
                        }
                    }
                    (active, session)
                };
                #[cfg(not(target_os = "macos"))]
                let (vpn_active, vpn_session): (bool, Option<String>) = (false, None);
                Ok(json!({
                    "platform": "ios-sim",
                    "wifi_enabled": true,
                    "wifi_ip": Value::Null,
                    "vpn_active": vpn_active,
                    "vpn_pkg": Value::Null,
                    "vpn_session": vpn_session,
                    "vpn_region": vpn_session,
                    "vpn_interface": Value::Null,
                }))
            }
            DevicePlatform::Ios => self.call_daemon("net_status", &json!({}), 15.0),
            DevicePlatform::Android => unreachable!(),
        }
    }

    pub fn shade(&self, open: bool) -> Result<Value> {
        let (_, _, w, h, _) = self.observe_raw().unwrap_or_else(|_| {
            let (w, h) = self
                .capture_image()
                .map(|i| (i.width() as i32, i.height() as i32))
                .unwrap_or((1179, 2556));
            (Vec::new(), String::new(), w, h, "ios".to_string())
        });
        let (x1, y1, x2, y2, dur) = if open {
            // Pull down from top-left (Notification Center on Face ID & Home button iPhones).
            (
                (w as f64 * 0.25) as i32,
                4,
                (w as f64 * 0.25) as i32,
                (h as f64 * 0.65) as i32,
                280,
            )
        } else {
            // Swipe up from bottom edge to dismiss Notification Center.
            (w / 2, (h - 8).max(1), w / 2, (h as f64 * 0.20) as i32, 240)
        };
        self.swipe_raw(x1, y1, x2, y2, dur)?;
        Ok(json!({
            "action": if open { "open" } else { "close" },
            "platform": self.info.platform.as_str(),
            "method": "edge_swipe",
            "swipe": [x1, y1, x2, y2],
        }))
    }
}
