use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::errors::{PhontrolError, Result};
use crate::state::resolve_cache_dir;

const SWIFT_OCR_SOURCE: &str = include_str!("swift/phontrol_ocr.swift");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrBox {
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub cx: i32,
    pub cy: i32,
    pub confidence: f64,
}

impl OcrBox {
    pub fn to_json(&self) -> Value {
        json!({
            "text": self.text,
            "x": self.x,
            "y": self.y,
            "w": self.w,
            "h": self.h,
            "cx": self.cx,
            "cy": self.cy,
            "confidence": (self.confidence * 1000.0).round() / 1000.0,
        })
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn run_with_timeout(mut cmd: Command, timeout_sec: f64) -> Result<(String, String, i32)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| PhontrolError::new("ocr_failed", format!("Failed to spawn process: {e}")))?;
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let h_out = thread::spawn(move || {
        let mut s = String::new();
        let _ = out_pipe.read_to_string(&mut s);
        s
    });
    let h_err = thread::spawn(move || {
        let mut s = String::new();
        let _ = err_pipe.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.max(0.2));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = h_out.join();
                    let _ = h_err.join();
                    return Err(PhontrolError::timeout(
                        format!("OCR helper timed out after {:.1}s.", timeout_sec),
                        None,
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(PhontrolError::new(
                    "ocr_failed",
                    format!("Process wait failed: {e}"),
                ));
            }
        }
    };
    let stdout = h_out.join().unwrap_or_default();
    let stderr = h_err.join().unwrap_or_default();
    Ok((stdout, stderr, status.code().unwrap_or(-1)))
}

pub fn ocr_cache_binary_path() -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(SWIFT_OCR_SOURCE.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    resolve_cache_dir().join(format!("phontrol-ocr-{}", &hex[..12]))
}

pub fn probe_ocr_backend() -> (String, bool, String) {
    if cfg!(target_os = "macos") {
        let bin = ocr_cache_binary_path();
        if bin.is_file() {
            return (
                "apple_vision".to_string(),
                true,
                format!(
                    "cached binary ({})",
                    bin.file_name().unwrap_or_default().to_string_lossy()
                ),
            );
        }
        if let Some(swiftc) = find_in_path("swiftc") {
            return (
                "apple_vision".to_string(),
                true,
                format!("swiftc available ({})", swiftc.display()),
            );
        }
    }
    if let Some(tess) = find_in_path("tesseract") {
        return (
            "tesseract".to_string(),
            true,
            format!("tesseract available ({})", tess.display()),
        );
    }
    (
        "none".to_string(),
        false,
        "No OCR backend found (install Xcode Command Line Tools on macOS or `tesseract` on Linux)."
            .to_string(),
    )
}

fn ensure_macos_ocr_binary() -> Result<PathBuf> {
    let bin_path = ocr_cache_binary_path();
    if bin_path.is_file() {
        return Ok(bin_path);
    }
    let Some(swiftc) = find_in_path("swiftc") else {
        return Err(PhontrolError::new(
            "ocr_unavailable",
            "swiftc not found on PATH.",
        ));
    };
    let cache_dir = resolve_cache_dir();
    fs::create_dir_all(&cache_dir)
        .map_err(|e| PhontrolError::new("io_error", format!("Failed to create cache dir: {e}")))?;
    let src_tmp = cache_dir.join(format!(".phontrol_ocr.{}.swift", std::process::id()));
    let bin_tmp = cache_dir.join(format!(".phontrol_ocr.{}.bin", std::process::id()));
    fs::write(&src_tmp, SWIFT_OCR_SOURCE).map_err(|e| {
        PhontrolError::new("io_error", format!("Failed to write Swift OCR source: {e}"))
    })?;

    let mut cmd = Command::new(&swiftc);
    cmd.args(["-O", "-framework", "Vision", "-framework", "AppKit"])
        .arg(&src_tmp)
        .arg("-o")
        .arg(&bin_tmp);
    let res = run_with_timeout(cmd, 60.0);
    let _ = fs::remove_file(&src_tmp);
    let (_, stderr, code) = res?;
    if code != 0 || !bin_tmp.is_file() {
        let _ = fs::remove_file(&bin_tmp);
        return Err(PhontrolError::new(
            "ocr_compile_failed",
            format!(
                "Failed to compile Apple Vision OCR helper: {}",
                stderr.trim()
            ),
        ));
    }
    fs::rename(&bin_tmp, &bin_path).map_err(|e| {
        let _ = fs::remove_file(&bin_tmp);
        PhontrolError::new("io_error", format!("Failed to cache OCR binary: {e}"))
    })?;
    Ok(bin_path)
}

pub fn parse_tesseract_tsv(tsv: &str) -> Vec<OcrBox> {
    type LineKey = (i32, i32, i32, i32);
    struct Group {
        words: Vec<String>,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        conf_sum: f64,
        conf_cnt: usize,
    }
    let mut groups: BTreeMap<LineKey, Group> = BTreeMap::new();
    for (idx, line) in tsv.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let Ok(conf) = cols[10].trim().parse::<f64>() else {
            continue;
        };
        if conf < 0.0 {
            continue;
        }
        let key: LineKey = (
            cols[1].parse().unwrap_or(0),
            cols[2].parse().unwrap_or(0),
            cols[3].parse().unwrap_or(0),
            cols[4].parse().unwrap_or(0),
        );
        let left: i32 = cols[6].parse().unwrap_or(0);
        let top: i32 = cols[7].parse().unwrap_or(0);
        let width: i32 = cols[8].parse().unwrap_or(0);
        let height: i32 = cols[9].parse().unwrap_or(0);
        if width <= 0 || height <= 0 {
            continue;
        }
        let norm_conf = (conf / 100.0).clamp(0.0, 1.0);
        let entry = groups.entry(key).or_insert_with(|| Group {
            words: Vec::new(),
            x1: left,
            y1: top,
            x2: left + width,
            y2: top + height,
            conf_sum: 0.0,
            conf_cnt: 0,
        });
        entry.words.push(text.to_string());
        entry.x1 = entry.x1.min(left);
        entry.y1 = entry.y1.min(top);
        entry.x2 = entry.x2.max(left + width);
        entry.y2 = entry.y2.max(top + height);
        entry.conf_sum += norm_conf;
        entry.conf_cnt += 1;
    }

    let mut boxes: Vec<OcrBox> = groups
        .into_values()
        .map(|g| {
            let w = (g.x2 - g.x1).max(1);
            let h = (g.y2 - g.y1).max(1);
            OcrBox {
                text: g.words.join(" "),
                x: g.x1,
                y: g.y1,
                w,
                h,
                cx: g.x1 + w / 2,
                cy: g.y1 + h / 2,
                confidence: if g.conf_cnt > 0 {
                    g.conf_sum / g.conf_cnt as f64
                } else {
                    0.0
                },
            }
        })
        .collect();
    boxes.sort_by_key(|b| (b.y, b.x));
    boxes
}

pub fn run_ocr_with_backend(image_path: &Path, timeout_sec: f64) -> Result<(Vec<OcrBox>, String)> {
    if !image_path.is_file() {
        return Err(PhontrolError::validation(
            "file_not_found",
            format!("Image file not found: {}", image_path.display()),
        ));
    }

    if cfg!(target_os = "macos")
        && let Ok(bin) = ensure_macos_ocr_binary()
    {
        let mut cmd = Command::new(&bin);
        cmd.arg(image_path);
        let (stdout, stderr, code) = run_with_timeout(cmd, timeout_sec)?;
        if code != 0 {
            return Err(PhontrolError::new(
                "ocr_failed",
                format!("Apple Vision OCR failed: {}", stderr.trim()),
            ));
        }
        let parsed: Value = serde_json::from_str(&stdout).map_err(|e| {
            PhontrolError::new("ocr_failed", format!("Invalid OCR JSON output: {e}"))
        })?;
        let mut boxes = Vec::new();
        if let Some(arr) = parsed.as_array() {
            for item in arr {
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if text.is_empty() {
                    continue;
                }
                let x = item.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                let y = item.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                let w = item.get("w").and_then(Value::as_i64).unwrap_or(0) as i32;
                let h = item.get("h").and_then(Value::as_i64).unwrap_or(0) as i32;
                let cx = item
                    .get("cx")
                    .and_then(Value::as_i64)
                    .map(|v| v as i32)
                    .unwrap_or(x + w / 2);
                let cy = item
                    .get("cy")
                    .and_then(Value::as_i64)
                    .map(|v| v as i32)
                    .unwrap_or(y + h / 2);
                let confidence = item
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                boxes.push(OcrBox {
                    text: text.to_string(),
                    x,
                    y,
                    w,
                    h,
                    cx,
                    cy,
                    confidence,
                });
            }
        }
        return Ok((boxes, "apple_vision".to_string()));
    }

    if let Some(tess) = find_in_path("tesseract") {
        let lang = std::env::var("PHONTROL_TESSERACT_LANG")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "eng".to_string());
        let mut cmd = Command::new(&tess);
        cmd.arg(image_path)
            .arg("stdout")
            .args(["-l", &lang, "--psm", "11", "tsv"]);
        let (stdout, stderr, code) = run_with_timeout(cmd, timeout_sec)?;
        if code != 0 {
            return Err(PhontrolError::new(
                "ocr_failed",
                format!("tesseract failed (exit {code}): {}", stderr.trim()),
            ));
        }
        return Ok((parse_tesseract_tsv(&stdout), "tesseract".to_string()));
    }

    Err(PhontrolError::new(
        "ocr_unavailable",
        "No local OCR backend available (install Xcode CLT on macOS or `tesseract` on Linux).",
    ))
}

pub fn run_ocr(image_path: &Path, timeout_sec: f64) -> Result<Vec<OcrBox>> {
    Ok(run_ocr_with_backend(image_path, timeout_sec)?.0)
}
