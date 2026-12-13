use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ocr::OcrBox;
use crate::state::{RefEntry, SessionBaseline};

pub const MAX_LABEL_LEN: usize = 160;
pub const PRUNE_LIMIT: usize = 4096;
pub const PRUNE_AGE: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn cx(&self) -> i32 {
        self.x + self.w / 2
    }

    pub fn cy(&self) -> i32 {
        self.y + self.h / 2
    }

    pub fn empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        if self.empty() || other.empty() {
            return false;
        }
        self.x < other.x + other.w
            && self.x + self.w > other.x
            && self.y < other.y + other.h
            && self.y + self.h > other.y
    }

    pub fn to_json(&self) -> Value {
        json!({
            "x": self.x,
            "y": self.y,
            "w": self.w,
            "h": self.h,
            "cx": self.cx(),
            "cy": self.cy(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Element {
    pub role: String,
    pub label: String,
    pub bounds: Rect,
    pub states: Vec<String>,
    pub source: String,
    pub path: String,
    pub resource_id: String,
    pub hint: String,
    pub password: bool,
    #[serde(rename = "ref")]
    pub ref_id: String,
    pub dup_index: usize,
    #[serde(skip)]
    pub full_text: String,
    #[serde(skip)]
    pub full_hint: String,
}

impl Element {
    /// Returns full, un-truncated (password-redacted) visible text & hint strings for matching.
    pub fn searchable_texts(&self) -> Vec<&str> {
        let mut out = Vec::new();
        let t = if !self.full_text.is_empty() {
            self.full_text.as_str()
        } else {
            self.label.as_str()
        };
        if !t.is_empty() {
            out.push(t);
        }
        let h = if !self.full_hint.is_empty() {
            self.full_hint.as_str()
        } else {
            self.hint.as_str()
        };
        if !h.is_empty() && !out.contains(&h) {
            out.push(h);
        }
        out
    }

    pub fn matches_query(&self, needle_low: &str, exact: bool) -> bool {
        self.searchable_texts().into_iter().any(|s| {
            let l = s.trim().to_lowercase();
            if exact {
                l == needle_low
            } else {
                l.contains(needle_low)
            }
        })
    }

    pub fn display_match_label(&self) -> &str {
        if !self.label.is_empty() {
            &self.label
        } else {
            &self.hint
        }
    }

    pub fn identity_key(&self, app_pkg: &str, rotation: i32) -> String {
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}",
            app_pkg, rotation, self.role, self.label, self.resource_id, self.path, self.dup_index
        )
    }

    pub fn render_line(&self) -> String {
        let mut parts = Vec::new();
        if self.source == "ocr" {
            parts.push("ocr".to_string());
        } else if !self.ref_id.is_empty() {
            parts.push(format!("[{}]", self.ref_id));
            parts.push(self.role.clone());
        } else {
            parts.push(self.role.clone());
        }

        if !self.label.is_empty() {
            let quoted = serde_json::to_string(&self.label)
                .unwrap_or_else(|_| format!("\"{}\"", self.label));
            parts.push(quoted);
        }
        parts.push(format!("@{},{}", self.bounds.cx(), self.bounds.cy()));
        if !self.states.is_empty() {
            parts.push(self.states.join(" "));
        }
        if !self.hint.is_empty() && self.label.is_empty() {
            let qh =
                serde_json::to_string(&self.hint).unwrap_or_else(|_| format!("\"{}\"", self.hint));
            parts.push(format!("hint={qh}"));
        }
        parts.join(" ")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ref": if self.ref_id.is_empty() { Value::Null } else { Value::String(self.ref_id.clone()) },
            "source": self.source,
            "role": self.role,
            "label": self.label,
            "x": self.bounds.cx(),
            "y": self.bounds.cy(),
            "bounds": self.bounds.to_json(),
            "states": self.states,
            "resource_id": self.resource_id,
            "password": self.password,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ScreenSnapshot {
    pub width: i32,
    pub height: i32,
    pub app_pkg: String,
    pub focus_window: String,
    pub rotation: i32,
    pub awake: bool,
    pub locked: bool,
    pub elements: Vec<Element>,
    pub ocr_elements: Vec<Element>,
    pub capture_uncertain: bool,
}

pub fn sanitize_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        let ok = code == 0x09
            || code == 0x0A
            || code == 0x0D
            || (0x20..=0xD7FF).contains(&code)
            || (0xE000..=0xFFFD).contains(&code)
            || (0x10000..=0x10FFFF).contains(&code);
        if ok {
            out.push(ch);
        }
    }
    out
}

pub fn format_label(raw: &str, max_len: usize) -> String {
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t') {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else if ch >= ' ' {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = collapsed.trim();
    let count = trimmed.chars().count();
    if count > max_len && max_len >= 2 {
        let mut s: String = trimmed.chars().take(max_len - 1).collect();
        s.push('…');
        s
    } else {
        trimmed.to_string()
    }
}

pub fn parse_bounds(raw: &str) -> Rect {
    static BOUNDS_RE: OnceLock<Regex> = OnceLock::new();
    let re =
        BOUNDS_RE.get_or_init(|| Regex::new(r"^\[(-?\d+),(-?\d+)\]\[(-?\d+),(-?\d+)\]$").unwrap());
    let Some(cap) = re.captures(raw.trim()) else {
        return Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
    };
    let x1: i32 = cap[1].parse().unwrap_or(0);
    let y1: i32 = cap[2].parse().unwrap_or(0);
    let x2: i32 = cap[3].parse().unwrap_or(0);
    let y2: i32 = cap[4].parse().unwrap_or(0);
    Rect {
        x: x1,
        y: y1,
        w: (x2 - x1).max(0),
        h: (y2 - y1).max(0),
    }
}

fn infer_role(
    class_name: &str,
    clickable: bool,
    checkable: bool,
    scrollable: bool,
) -> &'static str {
    let short = class_name
        .rsplit('.')
        .next()
        .unwrap_or(class_name)
        .to_lowercase();
    if short.contains("edittext") || short.contains("autocompletetextview") {
        "input"
    } else if short.contains("checkbox") {
        "checkbox"
    } else if short.contains("switch") || short.contains("togglebutton") {
        "switch"
    } else if short.contains("radiobutton") {
        "radio"
    } else if short.contains("button") {
        "button"
    } else if short.contains("seekbar") || short.contains("slider") {
        "slider"
    } else if short.contains("webview") {
        "webview"
    } else if short.contains("recyclerview")
        || short.contains("listview")
        || short.contains("scrollview")
    {
        "list"
    } else if short.contains("tab") {
        "tab"
    } else if short.contains("image") {
        if clickable { "button" } else { "image" }
    } else if short.contains("textview") {
        if clickable { "button" } else { "text" }
    } else if checkable {
        "checkbox"
    } else if clickable {
        "button"
    } else if scrollable {
        "list"
    } else {
        "view"
    }
}

fn is_true(val: Option<&str>) -> bool {
    matches!(val, Some(v) if v.eq_ignore_ascii_case("true"))
}

pub fn parse_hierarchy_xml(xml_text: &str) -> (i32, String, Vec<Element>, Vec<Rect>) {
    let cleaned = sanitize_xml(xml_text);
    if cleaned.trim().is_empty() {
        return (0, String::new(), Vec::new(), Vec::new());
    }
    let Ok(doc) = roxmltree::Document::parse(&cleaned) else {
        return (0, String::new(), Vec::new(), Vec::new());
    };
    let root = doc.root_element();
    let rotation: i32 = root
        .attribute("rotation")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut elements = Vec::new();
    let mut password_rects = Vec::new();
    let mut pkg_counts: HashMap<String, usize> = HashMap::new();

    fn walk(
        node: roxmltree::Node<'_, '_>,
        path_prefix: &str,
        elements: &mut Vec<Element>,
        password_rects: &mut Vec<Rect>,
        pkg_counts: &mut HashMap<String, usize>,
    ) {
        for (child_idx, child) in node
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "node")
            .enumerate()
        {
            let cur_path = if path_prefix.is_empty() {
                child_idx.to_string()
            } else {
                format!("{path_prefix}.{child_idx}")
            };

            let pkg = child.attribute("package").unwrap_or("").trim();
            if !pkg.is_empty() && pkg != "com.android.systemui" {
                *pkg_counts.entry(pkg.to_string()).or_insert(0) += 1;
            }

            let bounds = parse_bounds(child.attribute("bounds").unwrap_or(""));
            let class_name = child.attribute("class").unwrap_or("");
            let clickable = is_true(child.attribute("clickable"));
            let long_clickable = is_true(child.attribute("long-clickable"));
            let checkable = is_true(child.attribute("checkable"));
            let checked = is_true(child.attribute("checked"));
            let enabled = child
                .attribute("enabled")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(true);
            let focused = is_true(child.attribute("focused"));
            let selected = is_true(child.attribute("selected"));
            let scrollable = is_true(child.attribute("scrollable"));
            let password = is_true(child.attribute("password"));
            let resource_id = child
                .attribute("resource-id")
                .unwrap_or("")
                .trim()
                .to_string();

            let raw_text = child.attribute("text").unwrap_or("");
            let raw_desc = child.attribute("content-desc").unwrap_or("");
            let raw_hint = child.attribute("hint").unwrap_or("");

            if password && !bounds.empty() {
                password_rects.push(bounds);
            }

            let full_text = if password {
                if !raw_text.is_empty() {
                    "••••".to_string()
                } else {
                    String::new()
                }
            } else if !raw_text.is_empty() {
                raw_text.trim().to_string()
            } else if !raw_desc.is_empty() {
                raw_desc.trim().to_string()
            } else {
                String::new()
            };
            let full_hint = if password {
                String::new()
            } else {
                raw_hint.trim().to_string()
            };
            let label = if password {
                full_text.clone()
            } else if !raw_text.is_empty() {
                format_label(raw_text, MAX_LABEL_LEN)
            } else if !raw_desc.is_empty() {
                format_label(raw_desc, MAX_LABEL_LEN)
            } else {
                String::new()
            };
            let hint = if password {
                String::new()
            } else {
                format_label(raw_hint, MAX_LABEL_LEN)
            };

            let role = infer_role(class_name, clickable, checkable, scrollable);
            let interactive =
                clickable || long_clickable || checkable || scrollable || role == "input";
            let has_text = !label.is_empty() || !hint.is_empty();

            if !bounds.empty() && (interactive || has_text) {
                let mut states = Vec::new();
                if !enabled {
                    states.push("disabled".to_string());
                }
                if focused {
                    states.push("focused".to_string());
                }
                if selected {
                    states.push("selected".to_string());
                }
                if checked {
                    states.push("checked".to_string());
                }
                if role == "input" {
                    states.push("editable".to_string());
                }
                if scrollable {
                    states.push("scrollable".to_string());
                }
                if clickable {
                    states.push("clickable".to_string());
                }
                if long_clickable {
                    states.push("long-clickable".to_string());
                }
                if checkable {
                    states.push("checkable".to_string());
                }
                if password {
                    states.push("password".to_string());
                }

                elements.push(Element {
                    role: role.to_string(),
                    label,
                    bounds,
                    states,
                    source: "tree".to_string(),
                    path: path_prefix.to_string(),
                    resource_id,
                    hint,
                    password,
                    ref_id: String::new(),
                    dup_index: 0,
                    full_text,
                    full_hint,
                });
            }

            walk(child, &cur_path, elements, password_rects, pkg_counts);
        }
    }

    walk(
        root,
        "",
        &mut elements,
        &mut password_rects,
        &mut pkg_counts,
    );

    let mut dup_counts: HashMap<String, usize> = HashMap::new();
    for elem in &mut elements {
        let base = format!(
            "{}\0{}\0{}\0{}",
            elem.role, elem.label, elem.resource_id, elem.path
        );
        let idx = *dup_counts.get(&base).unwrap_or(&0);
        elem.dup_index = idx;
        dup_counts.insert(base, idx + 1);
    }

    let app_pkg = pkg_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(k, _)| k)
        .unwrap_or_default();

    (rotation, app_pkg, elements, password_rects)
}

pub fn ocr_boxes_to_elements(boxes: &[OcrBox], password_rects: &[Rect]) -> Vec<Element> {
    let mut out = Vec::new();
    for b in boxes {
        let r = Rect {
            x: b.x,
            y: b.y,
            w: b.w,
            h: b.h,
        };
        let redacted = password_rects.iter().any(|pr| pr.intersects(&r));
        let full_text = if redacted {
            "••••".to_string()
        } else {
            b.text.trim().to_string()
        };
        let label = if redacted {
            "••••".to_string()
        } else {
            format_label(&b.text, MAX_LABEL_LEN)
        };
        if label.is_empty() {
            continue;
        }
        out.push(Element {
            role: "ocr".to_string(),
            label,
            bounds: r,
            states: if redacted {
                vec!["password".to_string()]
            } else {
                Vec::new()
            },
            source: "ocr".to_string(),
            path: String::new(),
            resource_id: String::new(),
            hint: String::new(),
            password: redacted,
            ref_id: String::new(),
            dup_index: 0,
            full_text,
            full_hint: String::new(),
        });
    }
    out
}

pub fn assign_refs(
    elements: &mut [Element],
    app_pkg: &str,
    rotation: i32,
    epoch: u64,
    generation: u64,
    mut next_ref: u64,
    ref_map: &mut HashMap<String, RefEntry>,
) -> u64 {
    for elem in elements.iter_mut() {
        if elem.source != "tree" {
            continue;
        }
        let key = elem.identity_key(app_pkg, rotation);
        let num = if let Some(entry) = ref_map.get_mut(&key) {
            entry.last_gen = generation;
            entry.ref_num
        } else {
            let n = next_ref;
            next_ref += 1;
            ref_map.insert(
                key,
                RefEntry {
                    ref_num: n,
                    last_gen: generation,
                },
            );
            n
        };
        elem.ref_id = format!("{epoch}.{num}");
    }

    if ref_map.len() > PRUNE_LIMIT {
        let cutoff = generation.saturating_sub(PRUNE_AGE);
        ref_map.retain(|_, v| v.last_gen >= cutoff);
    }
    next_ref
}

pub fn compute_view_lines(
    snapshot: &ScreenSnapshot,
    max_elements: Option<usize>,
    max_ocr: Option<usize>,
) -> (Vec<Element>, Vec<Element>, bool, bool) {
    let mut tree = snapshot.elements.clone();
    let mut tree_trunc = false;
    if let Some(lim) = max_elements
        && tree.len() > lim
    {
        tree.truncate(lim);
        tree_trunc = true;
    }
    let mut ocr = snapshot.ocr_elements.clone();
    let mut ocr_trunc = false;
    if let Some(lim) = max_ocr
        && ocr.len() > lim
    {
        ocr.truncate(lim);
        ocr_trunc = true;
    }
    (tree, ocr, tree_trunc, ocr_trunc)
}

#[allow(clippy::too_many_arguments)]
pub fn compute_diff_lines(
    prev_baseline: Option<&SessionBaseline>,
    snapshot: &ScreenSnapshot,
    epoch: u64,
    shown_tree: &[Element],
    shown_ocr: &[Element],
    ocr_enabled: bool,
    max_elements: Option<usize>,
    truncated: bool,
) -> (String, Vec<String>) {
    let Some(prev) = prev_baseline else {
        return ("full".to_string(), Vec::new());
    };
    if prev.epoch != epoch
        || prev.app_pkg != snapshot.app_pkg
        || prev.rotation != snapshot.rotation
        || prev.width != snapshot.width
        || prev.height != snapshot.height
        || prev.locked != snapshot.locked
        || prev.ocr_enabled != ocr_enabled
        || prev.max_elements != max_elements
        || prev.truncated
        || truncated
    {
        return ("full".to_string(), Vec::new());
    }

    let mut curr_tree: HashMap<String, String> = HashMap::new();
    for e in shown_tree {
        if !e.ref_id.is_empty() {
            curr_tree.insert(e.ref_id.clone(), e.render_line());
        }
    }

    let mut changes = Vec::new();
    for e in shown_tree {
        if e.ref_id.is_empty() {
            continue;
        }
        let line = e.render_line();
        match prev.tree_lines.get(&e.ref_id) {
            None => changes.push(format!("+ {line}")),
            Some(old) if old != &line => changes.push(format!("~ {line}")),
            _ => {}
        }
    }
    for (ref_id, old_line) in &prev.tree_lines {
        if !curr_tree.contains_key(ref_id) {
            changes.push(format!("- {old_line}"));
        }
    }

    if ocr_enabled {
        let prev_ocr: std::collections::HashSet<&String> = prev.ocr_lines.iter().collect();
        let curr_ocr_vec: Vec<String> = shown_ocr.iter().map(Element::render_line).collect();
        let curr_ocr: std::collections::HashSet<&String> = curr_ocr_vec.iter().collect();
        for line in &curr_ocr_vec {
            if !prev_ocr.contains(line) {
                changes.push(format!("+ {line}"));
            }
        }
        for line in &prev.ocr_lines {
            if !curr_ocr.contains(line) {
                changes.push(format!("- {line}"));
            }
        }
    }

    if changes.is_empty() {
        ("no_change".to_string(), Vec::new())
    } else {
        ("diff".to_string(), changes)
    }
}

/// Returns true if an element is directly interactive (button, input, toggle, clickable, editable, scrollable).
pub fn is_interactive_element(el: &Element) -> bool {
    if matches!(
        el.role.as_str(),
        "button" | "input" | "switch" | "checkbox" | "tab" | "link" | "toggle"
    ) {
        return true;
    }
    el.states.iter().any(|s| {
        matches!(
            s.as_str(),
            "clickable" | "editable" | "checkable" | "long-clickable" | "scrollable"
        )
    })
}

pub fn render_full_text(
    snapshot: &ScreenSnapshot,
    generation: u64,
    shown_tree: &[Element],
    shown_ocr: &[Element],
    tree_trunc: bool,
    ocr_trunc: bool,
) -> String {
    let orient = if snapshot.rotation == 1 || snapshot.rotation == 3 {
        "landscape"
    } else {
        "portrait"
    };
    let power = if snapshot.awake { "awake" } else { "asleep" };
    let lock = if snapshot.locked {
        "locked"
    } else {
        "unlocked"
    };
    let uncertain = if snapshot.capture_uncertain {
        " · capture_uncertain=true"
    } else {
        ""
    };
    let app = if snapshot.app_pkg.is_empty() {
        "unknown"
    } else {
        &snapshot.app_pkg
    };
    let mut lines = vec![format!(
        "screen {}x{} · app: {} · {} · {} · {} · gen={} (full){}",
        snapshot.width, snapshot.height, app, orient, power, lock, generation, uncertain
    )];
    for e in shown_tree {
        lines.push(e.render_line());
    }
    if tree_trunc {
        lines.push(format!(
            "... truncated ({} of {} UI elements shown; pass --all for full tree)",
            shown_tree.len(),
            snapshot.elements.len()
        ));
    }
    for e in shown_ocr {
        lines.push(e.render_line());
    }
    if ocr_trunc {
        lines.push(format!(
            "... truncated ({} of {} OCR items shown)",
            shown_ocr.len(),
            snapshot.ocr_elements.len()
        ));
    }
    lines.join("\n")
}
