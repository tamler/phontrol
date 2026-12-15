use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Cursor;
use std::time::{Duration, Instant};

use idevice::ReadWrite;
use idevice::dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::errors::{PhontrolError, Result};
use crate::ios::parse_cg_rect;
use crate::screen::{Element, Rect};

pub const RAX_SERVICE_NAME: &str = "com.apple.accessibility.axAuditDaemon.remoteAXService";
const RAX_HOST_API_VERSION: u64 = 7;
const RAX_CLIENT_TYPE: u64 = 2;
const MAX_ARCHIVE_DEPTH: usize = 200;
const MAX_WALK_ELEMENTS: usize = 400;

// AXPTranslatorRequest types (Apple AccessibilityPlatformTranslation)
const AXP_REQ_FRONTMOST_APP: u64 = 4;
const AXP_REQ_ATTRIBUTES: u64 = 5;

// AXP attribute IDs
const AXP_ATTR_CHILDREN: i64 = 8;
const AXP_ATTR_NAV_ORDER: i64 = 9;
const AXP_ATTR_FRAME: i64 = 21;
const AXP_ATTR_IDENTIFIER: i64 = 25;
const AXP_ATTR_IS_ELEMENT: i64 = 26;
const AXP_ATTR_IS_ENABLED: i64 = 27;
const AXP_ATTR_IS_FOCUSED: i64 = 28;
const AXP_ATTR_IS_SELECTED: i64 = 30;
const AXP_ATTR_IS_VISIBLE: i64 = 32;
const AXP_ATTR_LABEL: i64 = 33;
const AXP_ATTR_PLACEHOLDER: i64 = 42;
const AXP_ATTR_ROLE: i64 = 45;
const AXP_ATTR_VALUE: i64 = 53;
const AXP_ATTR_AUTOMATION_TYPE: i64 = 61;
const AXP_ATTR_VALUE_DESC: i64 = 64;
const AXP_ATTR_TRAITS: i64 = 77;

const RAX_WALK_ATTRS: &[i64] = &[
    AXP_ATTR_CHILDREN,
    AXP_ATTR_NAV_ORDER,
    AXP_ATTR_FRAME,
    AXP_ATTR_LABEL,
    AXP_ATTR_VALUE,
    AXP_ATTR_IS_ELEMENT,
    AXP_ATTR_IDENTIFIER,
    AXP_ATTR_AUTOMATION_TYPE,
    AXP_ATTR_TRAITS,
    AXP_ATTR_IS_ENABLED,
    AXP_ATTR_IS_SELECTED,
    AXP_ATTR_IS_FOCUSED,
    AXP_ATTR_PLACEHOLDER,
    AXP_ATTR_VALUE_DESC,
    AXP_ATTR_IS_VISIBLE,
    AXP_ATTR_ROLE,
];

// UIAccessibilityTraits secure-text private bit + XCUIElementTypeSecureTextField (50)
const XCUI_TYPE_SECURE_TEXT_FIELD: i64 = 50;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AxpObject {
    pub pid: i32,
    pub id: u64,
    pub is_app: bool,
}

#[derive(Debug, Clone)]
pub enum AxpVal {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Rect(f64, f64, f64, f64),
    Object(AxpObject),
    Array(Vec<AxpVal>),
    Dict(BTreeMap<String, AxpVal>),
    IntDict(BTreeMap<i64, AxpVal>),
    Response(Box<AxpResponse>),
}

impl AxpVal {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Uint(u) => i64::try_from(*u).ok(),
            Self::Bool(b) => Some(i64::from(*b)),
            Self::Float(f) => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(u) => Some(*u),
            Self::Int(n) if *n >= 0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Int(n) => Some(*n != 0),
            Self::Uint(u) => Some(*u != 0),
            _ => None,
        }
    }

    pub fn as_rect(&self) -> Option<(f64, f64, f64, f64)> {
        match self {
            Self::Rect(x, y, w, h) => Some((*x, *y, *w, *h)),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&AxpObject> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[AxpVal]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AxpResponse {
    pub request_type: i64,
    pub attribute: i64,
    pub notification: i64,
    pub error: i64,
    pub object: Option<AxpObject>,
    pub result: AxpVal,
}

#[derive(Debug, Clone)]
pub struct AxpRequest {
    pub req_type: u64,
    pub attribute: u64,
    pub object: Option<AxpObject>,
    pub attrs: Option<Vec<i64>>,
}

struct KeyedWriter {
    objects: Vec<plist::Value>,
    classes: HashMap<String, plist::Uid>,
}

impl KeyedWriter {
    fn new() -> Self {
        Self {
            objects: vec![plist::Value::String("$null".to_string())],
            classes: HashMap::new(),
        }
    }

    fn add(&mut self, v: plist::Value) -> plist::Uid {
        self.objects.push(v);
        plist::Uid::new((self.objects.len() - 1) as u64)
    }

    fn class_uid(&mut self, name: &str) -> plist::Uid {
        if let Some(&u) = self.classes.get(name) {
            return u;
        }
        let mut d = plist::Dictionary::new();
        d.insert("$classname".into(), plist::Value::String(name.to_string()));
        d.insert(
            "$classes".into(),
            plist::Value::Array(vec![
                plist::Value::String(name.to_string()),
                plist::Value::String("NSObject".to_string()),
            ]),
        );
        let u = self.add(plist::Value::Dictionary(d));
        self.classes.insert(name.to_string(), u);
        u
    }
}

/// Encode an `AXPTranslatorRequest` as a binary `NSKeyedArchiver` plist.
pub fn archive_axp_request(req: &AxpRequest) -> Result<Vec<u8>> {
    let mut w = KeyedWriter::new();
    // Reserve index 1 for root object, then fill it after child objects are appended.
    let root_uid = w.add(plist::Value::Dictionary(plist::Dictionary::new()));

    let trans_uid = if let Some(ref obj) = req.object {
        let cls = w.class_uid("AXPTranslationObject");
        let id_uid = w.add(plist::Value::Integer(obj.id.into()));
        let mut d = plist::Dictionary::new();
        d.insert("$class".into(), plist::Value::Uid(cls));
        d.insert(
            "bridgeDelegateToken".into(),
            plist::Value::Uid(plist::Uid::new(0)),
        );
        d.insert("didPopuldateAppInfo".into(), plist::Value::Boolean(false));
        d.insert(
            "isApplicationElement".into(),
            plist::Value::Boolean(obj.is_app),
        );
        d.insert("objectID".into(), plist::Value::Uid(id_uid));
        d.insert("pid".into(), plist::Value::Integer((obj.pid as u64).into()));
        d.insert(
            "rawElementData".into(),
            plist::Value::Uid(plist::Uid::new(0)),
        );
        w.add(plist::Value::Dictionary(d))
    } else {
        plist::Uid::new(0)
    };

    let params_uid = if let Some(ref attrs) = req.attrs {
        let mut items = Vec::with_capacity(attrs.len());
        for &a in attrs {
            items.push(plist::Value::Uid(w.add(plist::Value::Integer(a.into()))));
        }
        let arr_cls = w.class_uid("NSArray");
        let mut arr_dict = plist::Dictionary::new();
        arr_dict.insert("$class".into(), plist::Value::Uid(arr_cls));
        arr_dict.insert("NS.objects".into(), plist::Value::Array(items));
        let arr_uid = w.add(plist::Value::Dictionary(arr_dict));

        let key_uid = w.add(plist::Value::String("attributes".to_string()));
        let dict_cls = w.class_uid("NSDictionary");
        let mut pdict = plist::Dictionary::new();
        pdict.insert("$class".into(), plist::Value::Uid(dict_cls));
        pdict.insert(
            "NS.keys".into(),
            plist::Value::Array(vec![plist::Value::Uid(key_uid)]),
        );
        pdict.insert(
            "NS.objects".into(),
            plist::Value::Array(vec![plist::Value::Uid(arr_uid)]),
        );
        w.add(plist::Value::Dictionary(pdict))
    } else {
        plist::Uid::new(0)
    };

    let req_cls = w.class_uid("AXPTranslatorRequest");
    let mut root = plist::Dictionary::new();
    root.insert(
        "requestType".into(),
        plist::Value::Integer(req.req_type.into()),
    );
    root.insert(
        "attributeType".into(),
        plist::Value::Integer(req.attribute.into()),
    );
    root.insert("actionType".into(), plist::Value::Integer(0u64.into()));
    root.insert(
        "clientType".into(),
        plist::Value::Integer(RAX_CLIENT_TYPE.into()),
    );
    root.insert("translation".into(), plist::Value::Uid(trans_uid));
    root.insert("parameters".into(), plist::Value::Uid(params_uid));
    root.insert("$class".into(), plist::Value::Uid(req_cls));
    w.objects[root_uid.get() as usize] = plist::Value::Dictionary(root);

    let mut top_dict = plist::Dictionary::new();
    top_dict.insert("root".into(), plist::Value::Uid(root_uid));

    let mut archive = plist::Dictionary::new();
    archive.insert(
        "$archiver".into(),
        plist::Value::String("NSKeyedArchiver".to_string()),
    );
    archive.insert("$version".into(), plist::Value::Integer(100_000u64.into()));
    archive.insert("$top".into(), plist::Value::Dictionary(top_dict));
    archive.insert("$objects".into(), plist::Value::Array(w.objects));

    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(archive)).map_err(|e| {
        PhontrolError::new(
            "rax_encode_error",
            format!("Failed archiving AXP request: {e}"),
        )
    })?;
    Ok(buf)
}

/// Decode an `NSKeyedArchiver` binary plist returned by `remoteAXService`.
pub fn unarchive_axp(bytes: &[u8]) -> Result<AxpVal> {
    let val = plist::Value::from_reader(Cursor::new(bytes))
        .map_err(|e| PhontrolError::new("rax_decode_error", format!("Invalid AXP plist: {e}")))?;
    let dict = val
        .as_dictionary()
        .ok_or_else(|| PhontrolError::new("rax_decode_error", "AXP archive root is not a dict"))?;
    let archiver = dict
        .get("$archiver")
        .and_then(plist::Value::as_string)
        .unwrap_or("");
    if archiver != "NSKeyedArchiver" {
        return Err(PhontrolError::new(
            "rax_decode_error",
            format!("Unexpected archiver {archiver:?}"),
        ));
    }
    let objects = dict
        .get("$objects")
        .and_then(plist::Value::as_array)
        .ok_or_else(|| PhontrolError::new("rax_decode_error", "Missing $objects in archive"))?;
    let root = dict
        .get("$top")
        .and_then(plist::Value::as_dictionary)
        .and_then(|t| t.get("root"))
        .ok_or_else(|| PhontrolError::new("rax_decode_error", "Missing $top.root in archive"))?;

    resolve_axp(objects, root, 0)
}

fn class_name_of<'a>(objects: &'a [plist::Value], cls_ref: Option<&plist::Value>) -> &'a str {
    let Some(uid) = cls_ref.and_then(plist::Value::as_uid) else {
        return "";
    };
    objects
        .get(uid.get() as usize)
        .and_then(plist::Value::as_dictionary)
        .and_then(|d| d.get("$classname"))
        .and_then(plist::Value::as_string)
        .unwrap_or("")
}

fn resolve_axp(objects: &[plist::Value], v: &plist::Value, depth: usize) -> Result<AxpVal> {
    if depth > MAX_ARCHIVE_DEPTH {
        return Err(PhontrolError::new(
            "rax_decode_error",
            "AXP archive nested too deep",
        ));
    }
    match v {
        plist::Value::Uid(u) => {
            let idx = u.get() as usize;
            let obj = objects.get(idx).ok_or_else(|| {
                PhontrolError::new("rax_decode_error", format!("UID {idx} out of bounds"))
            })?;
            if obj.as_string() == Some("$null") {
                return Ok(AxpVal::Null);
            }
            let Some(m) = obj.as_dictionary() else {
                return resolve_axp(objects, obj, depth + 1);
            };
            let cls = class_name_of(objects, m.get("$class"));
            match cls {
                "NSDictionary" | "NSMutableDictionary" => {
                    let keys = m.get("NS.keys").and_then(plist::Value::as_array);
                    let vals = m.get("NS.objects").and_then(plist::Value::as_array);
                    let (Some(keys), Some(vals)) = (keys, vals) else {
                        return Ok(AxpVal::Dict(BTreeMap::new()));
                    };
                    if keys.len() != vals.len() {
                        return Err(PhontrolError::new(
                            "rax_decode_error",
                            "Unbalanced NSDictionary",
                        ));
                    }
                    let mut all_int_keys = !keys.is_empty();
                    let mut resolved_pairs = Vec::with_capacity(keys.len());
                    for (k, val) in keys.iter().zip(vals.iter()) {
                        let rk = resolve_axp(objects, k, depth + 1)?;
                        let rv = resolve_axp(objects, val, depth + 1)?;
                        if rk.as_i64().is_none() {
                            all_int_keys = false;
                        }
                        resolved_pairs.push((rk, rv));
                    }
                    if all_int_keys {
                        let mut out = BTreeMap::new();
                        for (k, val) in resolved_pairs {
                            if let Some(ik) = k.as_i64() {
                                out.insert(ik, val);
                            }
                        }
                        Ok(AxpVal::IntDict(out))
                    } else {
                        let mut out = BTreeMap::new();
                        for (k, val) in resolved_pairs {
                            let ks = match k {
                                AxpVal::Str(s) => s,
                                AxpVal::Int(n) => n.to_string(),
                                AxpVal::Uint(u) => u.to_string(),
                                _ => continue,
                            };
                            out.insert(ks, val);
                        }
                        Ok(AxpVal::Dict(out))
                    }
                }
                "NSArray" | "NSMutableArray" | "NSSet" | "NSMutableSet" | "NSOrderedSet" => {
                    let items = m
                        .get("NS.objects")
                        .and_then(plist::Value::as_array)
                        .map(|a| a.as_slice())
                        .unwrap_or(&[]);
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(resolve_axp(objects, item, depth + 1)?);
                    }
                    Ok(AxpVal::Array(out))
                }
                "NSString" | "NSMutableString" => match m.get("NS.string") {
                    Some(s) => resolve_axp(objects, s, depth + 1),
                    None => Ok(AxpVal::Str(String::new())),
                },
                "NSAttributedString" | "NSMutableAttributedString" => match m.get("NSString") {
                    Some(s) => resolve_axp(objects, s, depth + 1),
                    None => Ok(AxpVal::Str(String::new())),
                },
                "NSData" | "NSMutableData" => match m.get("NS.data") {
                    Some(d) => resolve_axp(objects, d, depth + 1),
                    None => Ok(AxpVal::Bytes(Vec::new())),
                },
                "NSValue" => {
                    if let Some(rv) = m.get("NS.rectval") {
                        let rstr = resolve_axp(objects, rv, depth + 1)?;
                        if let Some(s) = rstr.as_str()
                            && let Some((x, y, w, h)) = parse_cg_rect(s)
                        {
                            return Ok(AxpVal::Rect(x, y, w, h));
                        }
                    }
                    Ok(AxpVal::Null)
                }
                "AXPTranslationObject" => {
                    let pid = m
                        .get("pid")
                        .and_then(|v| resolve_axp(objects, v, depth + 1).ok())
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0) as i32;
                    let id = m
                        .get("objectID")
                        .and_then(|v| resolve_axp(objects, v, depth + 1).ok())
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let is_app = m
                        .get("isApplicationElement")
                        .and_then(plist::Value::as_boolean)
                        .unwrap_or(false);
                    Ok(AxpVal::Object(AxpObject { pid, id, is_app }))
                }
                "AXPTranslatorResponse" => {
                    let request_type = m
                        .get("associatedRequestType")
                        .and_then(plist::Value::as_signed_integer)
                        .unwrap_or(0);
                    let attribute = m
                        .get("attribute")
                        .and_then(plist::Value::as_signed_integer)
                        .unwrap_or(0);
                    let notification = m
                        .get("notification")
                        .and_then(plist::Value::as_signed_integer)
                        .unwrap_or(0);
                    let error = m
                        .get("error")
                        .and_then(plist::Value::as_signed_integer)
                        .unwrap_or(0);
                    let object = m
                        .get("associatedTranslationObject")
                        .and_then(|v| resolve_axp(objects, v, depth + 1).ok())
                        .and_then(|v| match v {
                            AxpVal::Object(o) => Some(o),
                            _ => None,
                        });
                    let result = match m.get("resultData") {
                        Some(rd) => resolve_axp(objects, rd, depth + 1)?,
                        None => AxpVal::Null,
                    };
                    Ok(AxpVal::Response(Box::new(AxpResponse {
                        request_type,
                        attribute,
                        notification,
                        error,
                        object,
                        result,
                    })))
                }
                _ => {
                    let mut out = BTreeMap::new();
                    for (k, val) in m {
                        if k == "$class" {
                            continue;
                        }
                        out.insert(k.clone(), resolve_axp(objects, val, depth + 1)?);
                    }
                    Ok(AxpVal::Dict(out))
                }
            }
        }
        plist::Value::Boolean(b) => Ok(AxpVal::Bool(*b)),
        plist::Value::Integer(n) => {
            if let Some(i) = n.as_signed() {
                Ok(AxpVal::Int(i))
            } else if let Some(u) = n.as_unsigned() {
                Ok(AxpVal::Uint(u))
            } else {
                Ok(AxpVal::Int(0))
            }
        }
        plist::Value::Real(f) => Ok(AxpVal::Float(*f)),
        plist::Value::String(s) => Ok(AxpVal::Str(s.clone())),
        plist::Value::Data(b) => Ok(AxpVal::Bytes(b.clone())),
        plist::Value::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for item in a {
                out.push(resolve_axp(objects, item, depth + 1)?);
            }
            Ok(AxpVal::Array(out))
        }
        _ => Ok(AxpVal::Null),
    }
}

/// Map Apple `XCUIElementType` integer (`AutomationType`) or `AXPAttributeRole`
/// into `phontrol`'s canonical role string.
pub fn map_axp_role(automation_type: i64, axp_role: i64) -> &'static str {
    if axp_role == 9 {
        return "tab";
    }
    match automation_type {
        9..=13 => "button",  // Button / RadioButton / CheckBox / Disclosure / PopUp
        49..=52 => "input",  // TextField / SecureTextField / TextView / SearchField
        48 => "text",        // StaticText
        40 | 41 => "switch", // Switch / Toggle
        25 | 38 => "tab",    // Tab / TabBar
        75 => "cell",        // Cell
        43 | 44 => "image",  // Image / Icon
        33 => "slider",      // Slider
        39 => "picker",      // PickerWheel
        45..=47 => "list",   // Table / ScrollView / CollectionView
        42 => "link",        // Link
        20 => "key",         // Key
        7 | 8 => "dialog",   // Alert / Dialog
        _ => match axp_role {
            2 => "button",
            3 => "switch",
            6 | 14 => "text",
            7 => "image",
            13 => "slider",
            15 => "input",
            _ => "other",
        },
    }
}

fn build_dtx_raw_reply(
    channel: i32,
    incoming_msg_id: u32,
    incoming_conv_idx: u32,
    data_bytes: &[u8],
) -> Vec<u8> {
    let msg_type: u8 = if data_bytes.is_empty() { 0 } else { 3 };
    let payload_total = 16usize + data_bytes.len();
    let conv_idx = incoming_conv_idx.wrapping_add(1);
    let wire_channel = if conv_idx.is_multiple_of(2) {
        channel
    } else {
        -channel
    };
    let mut buf = Vec::with_capacity(32 + payload_total);
    buf.extend_from_slice(&0x1F3D5B79u32.to_le_bytes());
    buf.extend_from_slice(&32u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&(payload_total as u32).to_le_bytes());
    buf.extend_from_slice(&incoming_msg_id.to_le_bytes());
    buf.extend_from_slice(&conv_idx.to_le_bytes());
    buf.extend_from_slice(&wire_channel.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // expects_reply = 0
    // Payload header (16 bytes)
    buf.push(msg_type);
    buf.push(0);
    buf.push(0);
    buf.push(0);
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&(data_bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(data_bytes);
    buf
}

fn encode_ns_archived_u64(val: u64) -> Vec<u8> {
    ns_keyed_archive::encode::encode_to_bytes(plist::Value::Integer(val.into())).unwrap_or_default()
}

struct DtxFrame {
    identifier: u32,
    conversation_index: u32,
    channel: i32,
    expects_reply: bool,
    aux: Option<Aux>,
    selector: String,
}

/// Live pure-Rust `remoteAXService` DTX session over an RSD tunnel stream.
pub struct RaxSession {
    stream: Box<dyn ReadWrite>,
    next_id: u32,
    needs_ax: bool,
}

impl RaxSession {
    pub async fn connect(stream: Box<dyn ReadWrite>, timeout_sec: f64) -> Result<Self> {
        let mut sess = Self {
            stream,
            next_id: 1,
            needs_ax: false,
        };
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.clamp(2.0, 15.0));

        // 1. Announce capabilities
        let mut caps = plist::Dictionary::new();
        caps.insert(
            "com.apple.private.DTXBlockCompression".into(),
            plist::Value::Integer(2u64.into()),
        );
        caps.insert(
            "com.apple.private.DTXConnection".into(),
            plist::Value::Integer(1u64.into()),
        );
        sess.send_method(
            "_notifyOfPublishedCapabilities:",
            Some(vec![AuxValue::archived_value(plist::Value::Dictionary(
                caps,
            ))]),
            false,
        )
        .await?;

        // 2. Call deviceAPIVersion (while answering any incoming hostAPIVersion call from iOS)
        let ver_id = sess.send_method("deviceAPIVersion", None, true).await?;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(PhontrolError::device(
                    "rax_timeout",
                    "Timed out waiting for remoteAXService deviceAPIVersion.",
                ));
            }
            let frame = sess.read_next_dtx(rem).await?;
            if frame.identifier == ver_id && frame.conversation_index >= 1 {
                break;
            }
            sess.handle_incoming(&frame).await?;
        }

        // 3. Tell iOS we need accessibility
        sess.send_method(
            "clientNeedsAccessibility:",
            Some(vec![AuxValue::archived_value(plist::Value::Boolean(true))]),
            false,
        )
        .await?;
        sess.needs_ax = true;
        Ok(sess)
    }

    async fn send_method(
        &mut self,
        selector: &str,
        args: Option<Vec<AuxValue>>,
        expect_reply: bool,
    ) -> Result<u32> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let mheader = MessageHeader::new(0, 1, id, 0, 0, expect_reply);
        let pheader = PayloadHeader::method_invocation();
        let aux = args.map(Aux::from_values);
        let msg = Message::new(
            mheader,
            pheader,
            aux,
            Some(plist::Value::String(selector.to_string())),
        );
        let wire = msg.serialize();
        self.stream.write_all(&wire).await.map_err(|e| {
            PhontrolError::device(
                "rax_io_error",
                format!("Failed sending DTX {selector}: {e}"),
            )
        })?;
        self.stream.flush().await.map_err(|e| {
            PhontrolError::device(
                "rax_io_error",
                format!("Failed flushing DTX {selector}: {e}"),
            )
        })?;
        Ok(id)
    }

    async fn read_next_dtx(&mut self, timeout: Duration) -> Result<DtxFrame> {
        let mut hdr = [0u8; 32];
        tokio::time::timeout(timeout, self.stream.read_exact(&mut hdr))
            .await
            .map_err(|_| PhontrolError::device("rax_timeout", "Timed out reading DTX header"))?
            .map_err(|e| {
                PhontrolError::device("rax_io_error", format!("DTX read header failed: {e}"))
            })?;

        let length = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
        let identifier = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
        let conversation_index = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
        let channel = i32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
        let expects_reply = u32::from_le_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]) != 0;

        if length > 32 * 1024 * 1024 {
            return Err(PhontrolError::device(
                "rax_protocol_error",
                "Oversized DTX frame",
            ));
        }
        let mut body = vec![0u8; length];
        if length > 0 {
            tokio::time::timeout(timeout, self.stream.read_exact(&mut body))
                .await
                .map_err(|_| PhontrolError::device("rax_timeout", "Timed out reading DTX payload"))?
                .map_err(|e| {
                    PhontrolError::device("rax_io_error", format!("DTX read body failed: {e}"))
                })?;
        }

        let mut aux = None;
        let mut selector = String::new();
        if body.len() >= 16 {
            let aux_len = u32::from_le_bytes([body[4], body[5], body[6], body[7]]) as usize;
            let aux_end = 16usize.saturating_add(aux_len).min(body.len());
            if aux_len > 0 && aux_end <= body.len() {
                aux = Aux::from_bytes(body[16..aux_end].to_vec()).ok();
            }
            if aux_end < body.len()
                && let Ok(AxpVal::Str(s)) = unarchive_axp(&body[aux_end..])
            {
                selector = s;
            }
        }

        Ok(DtxFrame {
            identifier,
            conversation_index,
            channel,
            expects_reply,
            aux,
            selector,
        })
    }

    async fn handle_incoming(&mut self, frame: &DtxFrame) -> Result<Option<AxpResponse>> {
        if frame.selector == "hostAPIVersion" {
            let payload = encode_ns_archived_u64(RAX_HOST_API_VERSION);
            let reply = build_dtx_raw_reply(
                frame.channel,
                frame.identifier,
                frame.conversation_index,
                &payload,
            );
            let _ = self.stream.write_all(&reply).await;
            let _ = self.stream.flush().await;
            return Ok(None);
        }
        if frame.expects_reply {
            let ack = build_dtx_raw_reply(
                frame.channel,
                frame.identifier,
                frame.conversation_index,
                &[],
            );
            let _ = self.stream.write_all(&ack).await;
            let _ = self.stream.flush().await;
        }
        if frame.selector == "processDataFromRemoteDevice:"
            && let Some(ref aux) = frame.aux
        {
            for v in &aux.values {
                if let AuxValue::Array(bytes) = v
                    && let Ok(AxpVal::Response(resp)) = unarchive_axp(bytes)
                {
                    return Ok(Some(*resp));
                }
            }
        }
        Ok(None)
    }

    async fn axp_call(&mut self, req: &AxpRequest, timeout: Duration) -> Result<AxpResponse> {
        let archived = archive_axp_request(req)?;
        self.send_method(
            "processDataFromHost:",
            Some(vec![AuxValue::Array(archived)]),
            false,
        )
        .await?;

        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(PhontrolError::device(
                    "rax_timeout",
                    "Timed out waiting for AXPTranslatorResponse",
                ));
            }
            let msg = self.read_next_dtx(rem).await?;
            if let Some(resp) = self.handle_incoming(&msg).await? {
                // Skip unsolicited notifications / treeDump pushes while waiting for direct reply.
                if resp.notification != 0 || resp.request_type == 11 {
                    continue;
                }
                return Ok(resp);
            }
        }
    }

    /// Walk the frontmost app's live accessibility tree and return `phontrol` Elements + app PID.
    pub async fn walk_elements(
        &mut self,
        scale_x: f64,
        scale_y: f64,
        screen_w: i32,
        screen_h: i32,
    ) -> Result<(Vec<Element>, i32)> {
        let budget = Instant::now() + Duration::from_secs(6);
        let front = self
            .axp_call(
                &AxpRequest {
                    req_type: AXP_REQ_FRONTMOST_APP,
                    attribute: 0,
                    object: None,
                    attrs: None,
                },
                Duration::from_secs(4),
            )
            .await?;

        let root_obj = front
            .result
            .as_object()
            .cloned()
            .or(front.object)
            .ok_or_else(|| {
                PhontrolError::device("rax_empty", "remoteAXService returned no frontmost app")
            })?;
        let app_pid = root_obj.pid;

        let mut elements = Vec::new();
        let mut queue: VecDeque<(AxpObject, String)> = VecDeque::new();
        let mut visited: std::collections::HashSet<(i32, u64)> = std::collections::HashSet::new();
        queue.push_back((root_obj.clone(), "0".to_string()));
        visited.insert((root_obj.pid, root_obj.id));

        while let Some((obj, path)) = queue.pop_front() {
            if elements.len() >= MAX_WALK_ELEMENTS || Instant::now() >= budget {
                break;
            }
            let rem = budget
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2));
            let Ok(resp) = self
                .axp_call(
                    &AxpRequest {
                        req_type: AXP_REQ_ATTRIBUTES,
                        attribute: 0,
                        object: Some(obj.clone()),
                        attrs: Some(RAX_WALK_ATTRS.to_vec()),
                    },
                    rem,
                )
                .await
            else {
                break;
            };

            let AxpVal::IntDict(ref attrs) = resp.result else {
                continue;
            };

            // Queue children in navigation order (falling back to regular children)
            let child_list = attrs
                .get(&AXP_ATTR_NAV_ORDER)
                .and_then(AxpVal::as_array)
                .filter(|a| !a.is_empty())
                .or_else(|| attrs.get(&AXP_ATTR_CHILDREN).and_then(AxpVal::as_array));
            if let Some(children) = child_list {
                for (idx, child) in children.iter().enumerate() {
                    if let Some(cobj) = child.as_object()
                        && visited.insert((cobj.pid, cobj.id))
                    {
                        queue.push_back((cobj.clone(), format!("{path}/{idx}")));
                    }
                }
            }

            let is_visible = attrs
                .get(&AXP_ATTR_IS_VISIBLE)
                .and_then(AxpVal::as_bool)
                .unwrap_or(true);
            if !is_visible {
                continue;
            }

            let Some((fx, fy, fw, fh)) = attrs.get(&AXP_ATTR_FRAME).and_then(AxpVal::as_rect)
            else {
                continue;
            };
            let mut x1 = (fx * scale_x).round() as i32;
            let mut y1 = (fy * scale_y).round() as i32;
            let mut x2 = ((fx + fw) * scale_x).round() as i32;
            let mut y2 = ((fy + fh) * scale_y).round() as i32;
            if screen_w > 0 && screen_h > 0 {
                x1 = x1.clamp(0, screen_w);
                x2 = x2.clamp(0, screen_w);
                y1 = y1.clamp(0, screen_h);
                y2 = y2.clamp(0, screen_h);
            }
            let bounds = Rect {
                x: x1,
                y: y1,
                w: (x2 - x1).max(0),
                h: (y2 - y1).max(0),
            };
            if bounds.w < 4 || bounds.h < 4 {
                continue;
            }

            let auto_type = attrs
                .get(&AXP_ATTR_AUTOMATION_TYPE)
                .and_then(AxpVal::as_i64)
                .unwrap_or(0);
            let axp_role = attrs
                .get(&AXP_ATTR_ROLE)
                .and_then(AxpVal::as_i64)
                .unwrap_or(0);
            let traits = attrs
                .get(&AXP_ATTR_TRAITS)
                .and_then(AxpVal::as_u64)
                .unwrap_or(0);
            let is_element = attrs
                .get(&AXP_ATTR_IS_ELEMENT)
                .and_then(AxpVal::as_bool)
                .unwrap_or(false);
            let enabled = attrs
                .get(&AXP_ATTR_IS_ENABLED)
                .and_then(AxpVal::as_bool)
                .unwrap_or(true);
            let focused = attrs
                .get(&AXP_ATTR_IS_FOCUSED)
                .and_then(AxpVal::as_bool)
                .unwrap_or(false);
            let selected = attrs
                .get(&AXP_ATTR_IS_SELECTED)
                .and_then(AxpVal::as_bool)
                .unwrap_or(false);

            let role = map_axp_role(auto_type, axp_role);
            let is_password =
                auto_type == XCUI_TYPE_SECURE_TEXT_FIELD || (traits & (1u64 << 25)) != 0;
            let editable = role == "input";
            let scrollable = matches!(auto_type, 45 | 46 | 47 | 39);
            let interactive = matches!(
                role,
                "button"
                    | "input"
                    | "switch"
                    | "tab"
                    | "cell"
                    | "link"
                    | "slider"
                    | "picker"
                    | "key"
            );

            let raw_label = attrs
                .get(&AXP_ATTR_LABEL)
                .and_then(AxpVal::as_str)
                .unwrap_or("")
                .trim();
            let raw_val = attrs
                .get(&AXP_ATTR_VALUE_DESC)
                .and_then(AxpVal::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| attrs.get(&AXP_ATTR_VALUE).and_then(AxpVal::as_str))
                .unwrap_or("")
                .trim();
            let raw_ident = attrs
                .get(&AXP_ATTR_IDENTIFIER)
                .and_then(AxpVal::as_str)
                .unwrap_or("")
                .trim();
            let raw_placeholder = attrs
                .get(&AXP_ATTR_PLACEHOLDER)
                .and_then(AxpVal::as_str)
                .unwrap_or("")
                .trim();

            let full_text = if is_password && !raw_val.is_empty() {
                "••••".to_string()
            } else if editable && !raw_val.is_empty() {
                raw_val.to_string()
            } else if !raw_label.is_empty() {
                raw_label.to_string()
            } else if !raw_val.is_empty() {
                raw_val.to_string()
            } else {
                raw_ident.to_string()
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

            if !is_element && label.is_empty() && !interactive && !scrollable {
                continue;
            }
            if obj.is_app {
                continue;
            }

            let checked = if role == "switch" {
                raw_val == "1"
                    || raw_val.eq_ignore_ascii_case("true")
                    || raw_val.eq_ignore_ascii_case("on")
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
                bounds,
                states,
                source: "tree".to_string(),
                path,
                resource_id: raw_ident.to_string(),
                hint,
                password: is_password,
                ref_id: String::new(),
                dup_index: 0,
                full_text,
                full_hint,
            });
        }

        Ok((elements, app_pid))
    }

    pub async fn close(&mut self) {
        if self.needs_ax {
            let _ = self
                .send_method(
                    "clientNeedsAccessibility:",
                    Some(vec![AuxValue::archived_value(plist::Value::Boolean(false))]),
                    false,
                )
                .await;
            self.needs_ax = false;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }
}
