use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::errors::{PhontrolError, Result};
use crate::screen::{Element, Rect, sanitize_xml};

pub const DEFAULT_WDA_HTTP_URL: &str = "http://127.0.0.1:8100";

/// Map an Apple `XCUIElementType*` string to `phontrol`'s canonical role name.
pub fn map_xcui_role(xcui_type: &str) -> &'static str {
    let short = xcui_type
        .strip_prefix("XCUIElementType")
        .unwrap_or(xcui_type);
    match short {
        "Button" | "MenuItem" | "PopUpButton" | "CheckBox" | "RadioButton" => "button",
        "TextField" | "SecureTextField" | "SearchField" | "TextView" => "input",
        "StaticText" => "text",
        "Switch" | "Toggle" => "switch",
        "Tab" | "TabBar" => "tab",
        "Cell" => "cell",
        "Image" | "Icon" => "image",
        "Slider" => "slider",
        "Picker" | "PickerWheel" | "DatePicker" => "picker",
        "Table" | "CollectionView" | "ScrollView" => "list",
        "Link" => "link",
        "Alert" | "Sheet" | "Dialog" => "dialog",
        "NavigationBar" | "Toolbar" => "bar",
        "Key" => "key",
        _ => "other",
    }
}

pub fn is_xcui_scrollable(xcui_type: &str) -> bool {
    let short = xcui_type
        .strip_prefix("XCUIElementType")
        .unwrap_or(xcui_type);
    matches!(
        short,
        "ScrollView" | "Table" | "CollectionView" | "WebView" | "PickerWheel"
    )
}

pub fn is_xcui_interactive(xcui_type: &str) -> bool {
    let short = xcui_type
        .strip_prefix("XCUIElementType")
        .unwrap_or(xcui_type);
    matches!(
        short,
        "Button"
            | "TextField"
            | "SecureTextField"
            | "SearchField"
            | "TextView"
            | "Switch"
            | "Toggle"
            | "Tab"
            | "Cell"
            | "Link"
            | "Slider"
            | "PickerWheel"
            | "Key"
            | "Icon"
            | "CheckBox"
            | "RadioButton"
            | "MenuItem"
    )
}

/// Parse WebDriverAgent `/source` XML into `phontrol`'s native `Vec<Element>`,
/// scaling UIKit point coordinates to screenshot pixels (`scale_x`, `scale_y`)
/// and redacting `XCUIElementTypeSecureTextField` values.
///
/// Returns `(elements, foreground_bundle_id)`.
pub fn parse_wda_source_xml(
    xml_raw: &str,
    scale_x: f64,
    scale_y: f64,
    screen_w: i32,
    screen_h: i32,
) -> Result<(Vec<Element>, String)> {
    let cleaned = sanitize_xml(xml_raw);
    let doc = roxmltree::Document::parse(&cleaned).map_err(|e| {
        PhontrolError::new("wda_parse_error", format!("Invalid WDA source XML: {e}"))
    })?;

    let mut elements = Vec::new();
    let mut bundle_id = String::new();
    let mut path_stack: Vec<usize> = Vec::new();
    let mut clip_stack: Vec<Rect> = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        node: roxmltree::Node<'_, '_>,
        scale_x: f64,
        scale_y: f64,
        screen_w: i32,
        screen_h: i32,
        path_stack: &mut Vec<usize>,
        clip_stack: &mut Vec<Rect>,
        elements: &mut Vec<Element>,
        bundle_id: &mut String,
    ) {
        if !node.is_element() {
            return;
        }
        let tag = node.tag_name().name();
        let xtype = node.attribute("type").unwrap_or(tag);

        if (tag == "XCUIElementTypeApplication" || xtype == "XCUIElementTypeApplication")
            && bundle_id.is_empty()
            && let Some(name) = node.attribute("name").filter(|s| !s.is_empty())
        {
            // WDA Application nodes carry either bundleId or localized app name.
            *bundle_id = node
                .attribute("bundleId")
                .filter(|s| !s.is_empty())
                .unwrap_or(name)
                .to_string();
        }

        let visible = node
            .attribute("visible")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(true);
        let enabled = node
            .attribute("enabled")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(true);
        let accessible = node
            .attribute("accessible")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let focused = node
            .attribute("focused")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let selected = node
            .attribute("selected")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        let x = node
            .attribute("x")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let y = node
            .attribute("y")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let w = node
            .attribute("width")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let h = node
            .attribute("height")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let mut x1 = (x * scale_x).round() as i32;
        let mut y1 = (y * scale_y).round() as i32;
        let mut x2 = ((x + w) * scale_x).round() as i32;
        let mut y2 = ((y + h) * scale_y).round() as i32;

        if screen_w > 0 && screen_h > 0 {
            x1 = x1.clamp(0, screen_w);
            x2 = x2.clamp(0, screen_w);
            y1 = y1.clamp(0, screen_h);
            y2 = y2.clamp(0, screen_h);
        }

        // Clip against enclosing scroll containers so off-screen rows aren't tapped.
        let mut cx1 = x1;
        let mut cy1 = y1;
        let mut cx2 = x2;
        let mut cy2 = y2;
        for parent_clip in clip_stack.iter() {
            cx1 = cx1.max(parent_clip.x);
            cy1 = cy1.max(parent_clip.y);
            cx2 = cx2.min(parent_clip.x + parent_clip.w);
            cy2 = cy2.min(parent_clip.y + parent_clip.h);
        }
        let clipped = Rect {
            x: cx1,
            y: cy1,
            w: (cx2 - cx1).max(0),
            h: (cy2 - cy1).max(0),
        };

        let is_password = xtype.ends_with("SecureTextField");
        let role = map_xcui_role(xtype);
        let editable = matches!(role, "input");
        let scrollable = is_xcui_scrollable(xtype);
        let interactive = is_xcui_interactive(xtype);

        let raw_label = node.attribute("label").unwrap_or("").trim();
        let raw_name = node.attribute("name").unwrap_or("").trim();
        let raw_value = node.attribute("value").unwrap_or("").trim();
        let raw_placeholder = node.attribute("placeholderValue").unwrap_or("").trim();

        let full_text = if is_password && !raw_value.is_empty() {
            "••••".to_string()
        } else if !raw_value.is_empty() && editable {
            raw_value.to_string()
        } else if !raw_label.is_empty() {
            raw_label.to_string()
        } else if !raw_value.is_empty() {
            raw_value.to_string()
        } else {
            raw_name.to_string()
        };
        let full_hint = raw_placeholder.to_string();
        let label = crate::screen::format_label(
            if !full_text.is_empty() {
                &full_text
            } else {
                &full_hint
            },
            crate::screen::MAX_LABEL_LEN,
        );
        let hint = crate::screen::format_label(&full_hint, crate::screen::MAX_LABEL_LEN);

        let has_area = clipped.w >= 4 && clipped.h >= 4;
        let is_container = matches!(
            xtype.strip_prefix("XCUIElementType").unwrap_or(xtype),
            "Application" | "Window" | "Other" | "Group" | "LayoutArea" | "LayoutItem"
        );

        if visible
            && has_area
            && (!is_container || accessible || !label.is_empty())
            && (interactive || !label.is_empty() || scrollable)
        {
            let path = path_stack
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/");
            let checked = if role == "switch" {
                raw_value == "1" || raw_value.eq_ignore_ascii_case("true")
            } else {
                selected
            };
            let mut states = Vec::new();
            if interactive && enabled {
                states.push("clickable".to_string());
            }
            if editable {
                states.push("editable".to_string());
            }
            if scrollable {
                states.push("scrollable".to_string());
            }
            if !enabled {
                states.push("disabled".to_string());
            }
            if focused {
                states.push("focused".to_string());
            }
            if checked {
                states.push("checked".to_string());
            }
            if selected {
                states.push("selected".to_string());
            }
            if is_password {
                states.push("password".to_string());
            }
            elements.push(Element {
                role: role.to_string(),
                label,
                bounds: clipped,
                states,
                source: "tree".to_string(),
                path,
                resource_id: raw_name.to_string(),
                hint,
                password: is_password,
                ref_id: String::new(),
                dup_index: 0,
                full_text,
                full_hint,
            });
        }

        let pushed_clip = scrollable && has_area;
        if pushed_clip {
            clip_stack.push(clipped);
        }
        for (child_idx, child) in node.children().filter(|c| c.is_element()).enumerate() {
            path_stack.push(child_idx);
            walk(
                child, scale_x, scale_y, screen_w, screen_h, path_stack, clip_stack, elements,
                bundle_id,
            );
            path_stack.pop();
        }
        if pushed_clip {
            clip_stack.pop();
        }
    }

    let root = doc.root_element();
    walk(
        root,
        scale_x,
        scale_y,
        screen_w,
        screen_h,
        &mut path_stack,
        &mut clip_stack,
        &mut elements,
        &mut bundle_id,
    );

    Ok((elements, bundle_id))
}

/// Pure-Rust HTTP client for a WebDriverAgent endpoint (e.g. Simulator WDA at
/// `http://127.0.0.1:8100` or `PHONTROL_WDA_URL`). Loopback-only unless the
/// caller explicitly configures a remote URL via `PHONTROL_WDA_URL`.
#[derive(Debug, Clone)]
pub struct HttpWdaClient {
    host: String,
    port: u16,
    timeout: Duration,
}

impl HttpWdaClient {
    pub fn from_url(url: &str, timeout_sec: f64) -> Result<Self> {
        let stripped = url
            .trim()
            .strip_prefix("http://")
            .ok_or_else(|| {
                PhontrolError::validation(
                    "invalid_wda_url",
                    format!("WDA URL must start with http:// (got {url:?})."),
                )
            })?
            .trim_end_matches('/');
        let host_port = stripped.split('/').next().unwrap_or(stripped);
        let (host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
            let port_num: u16 = p.parse().map_err(|_| {
                PhontrolError::validation("invalid_wda_url", format!("Invalid WDA port in {url:?}"))
            })?;
            (h.to_string(), port_num)
        } else {
            (host_port.to_string(), 8100)
        };
        Ok(Self {
            host,
            port,
            timeout: Duration::from_secs_f64(timeout_sec.clamp(1.0, 60.0)),
        })
    }

    pub fn default_local(timeout_sec: f64) -> Self {
        let url = std::env::var("PHONTROL_WDA_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WDA_HTTP_URL.to_string());
        Self::from_url(&url, timeout_sec).unwrap_or(Self {
            host: "127.0.0.1".to_string(),
            port: 8100,
            timeout: Duration::from_secs_f64(timeout_sec.clamp(1.0, 60.0)),
        })
    }

    fn request_json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let addr_str = format!("{}:{}", self.host, self.port);
        let addr: SocketAddr = addr_str
            .to_socket_addrs()
            .map_err(|e| {
                PhontrolError::device(
                    "wda_unavailable",
                    format!("Cannot resolve WDA {addr_str}: {e}"),
                )
            })?
            .next()
            .ok_or_else(|| {
                PhontrolError::device("wda_unavailable", format!("No address for WDA {addr_str}"))
            })?;
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout).map_err(|e| {
            PhontrolError::device(
                "wda_unavailable",
                format!("WDA not reachable at http://{addr_str}: {e}"),
            )
        })?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let body_bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: phontrol\r\nAccept: application/json\r\nConnection: close\r\n",
            self.host, self.port
        );
        if let Some(ref b) = body_bytes {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                b.len()
            ));
        } else {
            req.push_str("\r\n");
        }
        stream
            .write_all(req.as_bytes())
            .map_err(|e| PhontrolError::device("wda_error", format!("WDA write failed: {e}")))?;
        if let Some(ref b) = body_bytes {
            stream.write_all(b).map_err(|e| {
                PhontrolError::device("wda_error", format!("WDA write failed: {e}"))
            })?;
        }
        let _ = stream.flush();

        let mut raw = Vec::new();
        stream
            .take(32 * 1024 * 1024)
            .read_to_end(&mut raw)
            .map_err(|e| PhontrolError::device("wda_error", format!("WDA read failed: {e}")))?;
        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| {
                PhontrolError::device("wda_error", "Malformed HTTP response from WDA")
            })?;
        let head = String::from_utf8_lossy(&raw[..sep]);
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let body_raw = decode_maybe_chunked(&head, &raw[sep + 4..]);
        let parsed: Value = serde_json::from_slice(&body_raw)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&body_raw).to_string() }));
        if status >= 400 {
            let msg = parsed["value"]["message"]
                .as_str()
                .or_else(|| parsed["message"].as_str())
                .unwrap_or("WDA request failed");
            return Err(PhontrolError::device(
                "wda_error",
                format!("WDA HTTP {status}: {msg}"),
            ));
        }
        Ok(parsed)
    }

    pub fn is_reachable(&self) -> bool {
        self.request_json("GET", "/status", None).is_ok()
    }

    pub fn status(&self) -> Result<Value> {
        self.request_json("GET", "/status", None)
    }

    pub fn ensure_session(&self) -> Result<String> {
        let st = self.status()?;
        if let Some(sid) = st["sessionId"].as_str().filter(|s| !s.is_empty()) {
            return Ok(sid.to_string());
        }
        let created =
            self.request_json("POST", "/session", Some(&json!({ "capabilities": {} })))?;
        created["sessionId"]
            .as_str()
            .or_else(|| created["value"]["sessionId"].as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| PhontrolError::device("wda_error", "WDA did not return a sessionId"))
    }

    pub fn source(&self) -> Result<String> {
        let res = self.request_json("GET", "/source", None)?;
        res["value"]
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| PhontrolError::device("wda_error", "WDA /source returned no XML"))
    }

    pub fn screenshot_png(&self) -> Result<Vec<u8>> {
        let res = self.request_json("GET", "/screenshot", None)?;
        let b64 = res["value"].as_str().ok_or_else(|| {
            PhontrolError::device("wda_error", "WDA /screenshot returned no image")
        })?;
        base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| {
                PhontrolError::device("wda_error", format!("Invalid base64 screenshot: {e}"))
            })
    }

    pub fn window_size_points(&self) -> Result<(i32, i32)> {
        let sid = self.ensure_session()?;
        let res = self.request_json("GET", &format!("/session/{sid}/window/size"), None)?;
        let w = res["value"]["width"].as_i64().unwrap_or(0) as i32;
        let h = res["value"]["height"].as_i64().unwrap_or(0) as i32;
        if w > 0 && h > 0 {
            Ok((w, h))
        } else {
            Err(PhontrolError::device(
                "wda_error",
                "Invalid window size from WDA",
            ))
        }
    }

    pub fn tap_points(&self, x: f64, y: f64) -> Result<()> {
        let sid = self.ensure_session()?;
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": x.round() as i64, "y": y.round() as i64 },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pause", "duration": 50 },
                    { "type": "pointerUp", "button": 0 }
                ]
            }]
        });
        let _ = self.request_json("POST", &format!("/session/{sid}/actions"), Some(&actions))?;
        Ok(())
    }

    pub fn hold_points(&self, x: f64, y: f64, duration_ms: u32) -> Result<()> {
        let sid = self.ensure_session()?;
        let _ = self.request_json(
            "POST",
            &format!("/session/{sid}/wda/touchAndHold"),
            Some(&json!({
                "x": x,
                "y": y,
                "duration": (duration_ms as f64) / 1000.0
            })),
        )?;
        Ok(())
    }

    pub fn swipe_points(&self, x1: f64, y1: f64, x2: f64, y2: f64, duration_ms: u32) -> Result<()> {
        let sid = self.ensure_session()?;
        let _ = self.request_json(
            "POST",
            &format!("/session/{sid}/wda/dragfromtoforduration"),
            Some(&json!({
                "fromX": x1,
                "fromY": y1,
                "toX": x2,
                "toY": y2,
                "duration": ((duration_ms as f64) / 1000.0).clamp(0.05, 10.0)
            })),
        )?;
        Ok(())
    }

    pub fn send_keys(&self, text: &str) -> Result<()> {
        let sid = self.ensure_session()?;
        let chars: Vec<String> = text.chars().map(|c| c.to_string()).collect();
        let _ = self.request_json(
            "POST",
            &format!("/session/{sid}/wda/keys"),
            Some(&json!({ "value": chars })),
        )?;
        Ok(())
    }

    pub fn press_button(&self, name: &str) -> Result<()> {
        let sid = self.ensure_session()?;
        let _ = self.request_json(
            "POST",
            &format!("/session/{sid}/wda/pressButton"),
            Some(&json!({ "name": name })),
        )?;
        Ok(())
    }

    pub fn active_app_info(&self) -> Result<(String, String)> {
        let res = self.request_json("GET", "/wda/activeAppInfo", None)?;
        let bundle_id = res["value"]["bundleId"].as_str().unwrap_or("").to_string();
        let name = res["value"]["name"].as_str().unwrap_or("").to_string();
        Ok((bundle_id, name))
    }

    pub fn is_locked(&self) -> Result<bool> {
        let res = self.request_json("GET", "/wda/locked", None)?;
        Ok(res["value"].as_bool().unwrap_or(false))
    }
}

fn decode_maybe_chunked(head: &str, body_raw: &[u8]) -> Vec<u8> {
    let chunked = head.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    if !chunked {
        return body_raw.to_vec();
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body_raw.len() {
        let Some(crlf) = body_raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let sz_line = String::from_utf8_lossy(&body_raw[pos..pos + crlf]);
        let sz_hex = sz_line.split(';').next().unwrap_or("").trim();
        let Ok(sz) = usize::from_str_radix(sz_hex, 16) else {
            break;
        };
        pos = pos.saturating_add(crlf + 2);
        if sz == 0 || pos.saturating_add(sz) > body_raw.len() {
            break;
        }
        out.extend_from_slice(&body_raw[pos..pos + sz]);
        pos = pos.saturating_add(sz + 2);
    }
    out
}
