use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Cursor;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use serde_json::json;

use phontrol::adb::{
    AdbClient, AdbEndpoint, CmdOutput, ResolvedDevice, compute_device_key, quote_shell_args,
    validate_device_path, validate_package_name, validate_uri,
};
use phontrol::batch::{execute_batch, parse_batch_document};
use phontrol::conditions::{battery_reset, battery_set, battery_status, net_set, net_status};
use phontrol::diagnostics::{filter_logcat_lines, parse_gfxinfo};
use phontrol::driver::PhoneDriver;
use phontrol::errors::{EXIT_TIMEOUT, EXIT_USAGE, PhontrolError, Result};
use phontrol::intents::share_content;
use phontrol::macro_rec::{macro_record_step, macro_run, macro_start, macro_status, macro_stop};
use phontrol::media::{
    frame_mean_diff, has_valid_mp4_boxes, is_blank_image, parse_mediastore_row, take_screenshot,
};
use phontrol::notifications::{
    extract_otp_from_items, extract_otp_from_text, parse_notifications_dumpsys, wait_for_otp,
};
use phontrol::ocr::{OcrBox, parse_tesseract_tsv};
use phontrol::popups::{dismiss_popups, find_popup_action};
use phontrol::screen::{
    Element, Rect, ScreenSnapshot, assign_refs, compute_diff_lines, ocr_boxes_to_elements,
    parse_hierarchy_xml, sanitize_xml,
};
use phontrol::session::{session_start, session_status, session_stop};
use phontrol::skill::{BUNDLED_SKILL_MD, install_skill};
use phontrol::state::DeviceStateStore;
use phontrol::vision::{
    draw_annotations, draw_grid_overlay, find_template_in_image, parse_crop_rect, parse_scales,
};

fn encode_png(img: &DynamicImage) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png).unwrap();
    buf.into_inner()
}

fn solid_rgb(w: u32, h: u32, color: [u8; 3]) -> DynamicImage {
    let mut img = RgbImage::new(w, h);
    for p in img.pixels_mut() {
        *p = Rgb(color);
    }
    DynamicImage::ImageRgb8(img)
}

fn fill_box(img: &mut RgbImage, x1: u32, y1: u32, x2: u32, y2: u32, color: [u8; 3]) {
    for y in y1..y2.min(img.height()) {
        for x in x1..x2.min(img.width()) {
            img.put_pixel(x, y, Rgb(color));
        }
    }
}

type ShellHook = Box<dyn Fn(&[String]) -> Option<Result<CmdOutput>>>;

struct MockAdb {
    endpoint: AdbEndpoint,
    serial: String,
    frames: Vec<Vec<u8>>,
    frame_idx: RefCell<usize>,
    calls: RefCell<Vec<Vec<String>>>,
    pushed: RefCell<Vec<(PathBuf, String)>>,
    app_pkg: RefCell<String>,
    rotation: RefCell<i32>,
    hook: Option<ShellHook>,
}

impl MockAdb {
    fn new() -> Self {
        Self {
            endpoint: AdbEndpoint {
                host: "127.0.0.1".to_string(),
                port: 5037,
            },
            serial: "SER123456789".to_string(),
            frames: Vec::new(),
            frame_idx: RefCell::new(0),
            calls: RefCell::new(Vec::new()),
            pushed: RefCell::new(Vec::new()),
            app_pkg: RefCell::new("com.example.app".to_string()),
            rotation: RefCell::new(0),
            hook: None,
        }
    }

    fn with_frames(mut self, frames: Vec<Vec<u8>>) -> Self {
        self.frames = frames;
        self
    }

    fn with_hook<F>(mut self, f: F) -> Self
    where
        F: Fn(&[String]) -> Option<Result<CmdOutput>> + 'static,
    {
        self.hook = Some(Box::new(f));
        self
    }

    fn default_shell(&self, cmd: &str) -> CmdOutput {
        let app = self.app_pkg.borrow().clone();
        let rot = *self.rotation.borrow();
        let deg = rot * 90;
        if cmd == "wm size" {
            return CmdOutput {
                stdout: "Physical size: 720x1560\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd == "dumpsys window" {
            return CmdOutput {
                stdout: format!(
                    "mCurrentFocus=Window{{123 u0 {app}/.MainActivity}}\nmCurrentRotation=ROTATION_{deg}\nisKeyguardShowing=false\n"
                ),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd == "dumpsys power" {
            return CmdOutput {
                stdout: "mWakefulness=Awake\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd == "date +%s" {
            return CmdOutput {
                stdout: "1700000100\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd == "dumpsys battery" {
            return CmdOutput {
                stdout: "Current Battery Service state:\n  AC powered: false\n  USB powered: true\n  Wireless powered: false\n  status: 2\n  present: true\n  level: 82\n  scale: 100\n  temperature: 315\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd.starts_with("dumpsys gfxinfo") {
            return CmdOutput {
                stdout: "Total frames rendered: 120\nJanky frames: 6 (5.00%)\n50th percentile: 8ms\n90th percentile: 14ms\n95th percentile: 18ms\n99th percentile: 24ms\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd.starts_with("dumpsys meminfo") {
            return CmdOutput {
                stdout: "TOTAL PSS:   145000\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd.starts_with("ps -A") {
            return CmdOutput {
                stdout: "PID NAME\n4242 com.example.app\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        if cmd.contains("test -e") {
            return CmdOutput {
                stdout: "NO\n".into(),
                stderr: String::new(),
                returncode: 0,
            };
        }
        CmdOutput {
            stdout: String::new(),
            stderr: String::new(),
            returncode: 0,
        }
    }
}

impl AdbClient for MockAdb {
    fn endpoint(&self) -> &AdbEndpoint {
        &self.endpoint
    }

    fn run(
        &self,
        args: &[&str],
        _serial: Option<&str>,
        _timeout_sec: f64,
        _check: bool,
    ) -> Result<CmdOutput> {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.calls.borrow_mut().push(owned.clone());
        if args.first() == Some(&"push") && args.len() >= 3 {
            self.pushed
                .borrow_mut()
                .push((PathBuf::from(args[1]), args[2].to_string()));
        }
        if let Some(ref hook) = self.hook
            && let Some(res) = hook(&owned)
        {
            return res;
        }
        if args.first() == Some(&"shell") && args.len() >= 2 {
            return Ok(self.default_shell(args[1]));
        }
        Ok(CmdOutput {
            stdout: String::new(),
            stderr: String::new(),
            returncode: 0,
        })
    }

    fn run_bytes(
        &self,
        args: &[&str],
        _serial: Option<&str>,
        _timeout_sec: f64,
    ) -> Result<Vec<u8>> {
        self.calls
            .borrow_mut()
            .push(args.iter().map(|s| s.to_string()).collect());
        if self.frames.is_empty() {
            return Ok(encode_png(&solid_rgb(720, 1560, [40, 50, 60])));
        }
        let mut idx = self.frame_idx.borrow_mut();
        let i = (*idx).min(self.frames.len() - 1);
        *idx += 1;
        Ok(self.frames[i].clone())
    }

    fn connect_device_tcp(
        &self,
        _serial: &str,
        _device_port: u16,
        _timeout_sec: f64,
    ) -> Result<TcpStream> {
        Err(PhontrolError::new("u2_unavailable", "mock has no tcp"))
    }
}

fn make_driver<'a>(tmp: &Path, adb: &'a MockAdb, xml: &'static str) -> PhoneDriver<'a> {
    let dev = ResolvedDevice {
        serial: adb.serial.clone(),
        device_key: "devkey_test".to_string(),
        hardware_serial: "HW123".to_string(),
        hardware_id_available: true,
        endpoint: adb.endpoint.clone(),
    };
    let store = DeviceStateStore::new(tmp.join("state"), &dev.device_key).unwrap();
    let mut drv = PhoneDriver::new(adb, dev, store);
    drv.hierarchy_override = Some(Box::new(move |_| Ok(xml.to_string())));
    drv
}

// --- Core ADB, State, Screen, OCR tests ---

#[test]
fn test_adb_quoting_validators_and_device_key() {
    let q = quote_shell_args(&["echo", "hello world; rm -rf /", "a'b"]);
    assert!(q.contains("'hello world; rm -rf /'"));
    assert!(q.contains("'a'\"'\"'b'"));

    assert!(validate_package_name("com.example.app_1").is_ok());
    assert!(validate_package_name("bad;rm").is_err());
    assert!(validate_uri("https://example.com/a?b=1").is_ok());
    assert!(validate_uri("javascript:alert(1)").is_err());
    assert!(validate_device_path("/sdcard/DCIM/a.mp4").is_ok());
    assert!(validate_device_path("relative/path").is_err());

    let (k1, hw1) = compute_device_key("REALHW999", "SER123");
    let (k2, hw2) = compute_device_key("unknown", "SER123");
    assert!(hw1 && !hw2);
    assert!(k1.starts_with("hw_") && k1.len() == 19);
    assert!(k2.starts_with("tr_") && k2.len() == 19);
    assert_ne!(k1, k2);
}

#[test]
fn test_state_lock_epoch_and_corrupt_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let store = DeviceStateStore::new(tmp.path().join("state"), "dev1").unwrap();
    {
        let _g = store.lock(2.0).unwrap();
        assert_eq!(store.read_epoch().unwrap(), 1);
    }
    store.save_record(&json!({ "status": "running" })).unwrap();
    let ep2 = store.reset_refs().unwrap();
    assert_eq!(ep2, 2);
    assert!(store.load_record().is_some());

    // Corrupt refs.json recovers and bumps epoch
    std::fs::write(store.refs_path(), "{corrupt json").unwrap();
    let recovered = store.load_refs().unwrap();
    assert_eq!(recovered.epoch, 3);
}

#[test]
fn test_screen_xml_redaction_refs_and_diff() {
    let dirty = "<hierarchy rotation='0'>\x00\x07<node class='android.widget.EditText' text='supersecret' password='true' clickable='true' bounds='[10,20][300,80]'/><node class='android.widget.Button' text='Login' clickable='true' bounds='[10,100][300,180]'/></hierarchy>";
    let cleaned = sanitize_xml(dirty);
    assert!(!cleaned.contains('\x00'));
    let (rot, _, mut elems, pw_rects) = parse_hierarchy_xml(&cleaned);
    assert_eq!(rot, 0);
    assert_eq!(pw_rects.len(), 1);
    assert_eq!(elems[0].label, "••••");
    assert_eq!(elems[1].label, "Login");

    let ocr_boxes = vec![
        OcrBox {
            text: "supersecret".into(),
            x: 20,
            y: 30,
            w: 80,
            h: 20,
            cx: 60,
            cy: 40,
            confidence: 0.99,
        },
        OcrBox {
            text: "PLAY".into(),
            x: 20,
            y: 300,
            w: 80,
            h: 30,
            cx: 60,
            cy: 315,
            confidence: 0.95,
        },
    ];
    let ocr_elems = ocr_boxes_to_elements(&ocr_boxes, &pw_rects);
    assert_eq!(ocr_elems[0].label, "••••");
    assert_eq!(ocr_elems[1].label, "PLAY");

    let mut ref_map = std::collections::HashMap::new();
    let next = assign_refs(&mut elems, "com.test.app", 0, 1, 1, 1, &mut ref_map);
    assert_eq!(next, 3);
    assert_eq!(elems[0].ref_id, "1.1");
    assert_eq!(elems[1].ref_id, "1.2");

    let snap = ScreenSnapshot {
        width: 720,
        height: 1560,
        app_pkg: "com.test.app".into(),
        focus_window: "com.test.app/.Main".into(),
        rotation: 0,
        awake: true,
        locked: false,
        elements: elems.clone(),
        ocr_elements: Vec::new(),
        capture_uncertain: false,
    };
    let (mode, _) = compute_diff_lines(None, &snap, 1, &elems, &[], false, Some(120), false);
    assert_eq!(mode, "full");
}

#[test]
fn test_tesseract_tsv_parser() {
    let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
               5\t1\t1\t1\t1\t1\t10\t20\t40\t16\t92\tPLAY\n\
               5\t1\t1\t1\t1\t2\t58\t20\t50\t16\t88\tGAME\n\
               5\t1\t1\t1\t2\t1\t10\t50\t30\t14\t-1\t\n";
    let boxes = parse_tesseract_tsv(tsv);
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0].text, "PLAY GAME");
    assert_eq!(boxes[0].x, 10);
    assert_eq!(boxes[0].w, 98);
    assert!((boxes[0].confidence - 0.90).abs() < 0.01);
}

// --- Vision, Media, MP4, Template Matching ---

#[test]
fn test_vision_crop_grid_annotations_and_template_match() {
    assert_eq!(
        parse_crop_rect("10,20,100,200", 720, 1560).unwrap(),
        (10, 20, 100, 200)
    );
    assert!(parse_crop_rect("800,10,50,50", 720, 1560).is_err());
    assert_eq!(parse_scales("0.8, 1.0, 1.2").unwrap(), vec![0.8, 1.0, 1.2]);
    assert!(parse_scales("0.1").is_err());

    let mut rgb = RgbImage::from_pixel(360, 640, Rgb([18, 22, 34]));
    for y in (20..600).step_by(90) {
        fill_box(&mut rgb, 20, y, 340, y + 35, [35, 42, 60]);
    }
    // Distinct checkerboard icon at (210, 390, 266, 446)
    fill_box(&mut rgb, 210, 390, 266, 446, [52, 211, 153]);
    fill_box(&mut rgb, 222, 402, 254, 434, [15, 23, 42]);
    fill_box(&mut rgb, 232, 412, 244, 424, [255, 255, 255]);
    let scene = DynamicImage::ImageRgb8(rgb);

    let tmp = tempfile::tempdir().unwrap();
    let tpl_path = tmp.path().join("icon.png");
    scene.crop_imm(210, 390, 56, 56).save(&tpl_path).unwrap();

    let hit = find_template_in_image(&scene, &tpl_path, 0.9, None, &[1.0]).unwrap();
    assert_eq!(hit["found"], true);
    assert!(hit["score"].as_f64().unwrap() >= 0.99);
    assert_eq!(hit["bounds"], json!([210, 390, 266, 446]));
    assert_eq!(hit["center"], json!([238, 418]));

    // Cropped search preserves full device coordinates
    let crop_hit =
        find_template_in_image(&scene, &tpl_path, 0.9, Some("180,360,140,140"), &[1.0]).unwrap();
    assert_eq!(crop_hit["found"], true);
    assert_eq!(crop_hit["center"], json!([238, 418]));

    // Unrelated striped template misses
    let mut stripe = RgbImage::from_pixel(56, 56, Rgb([10, 10, 10]));
    for y in (0..56).step_by(6) {
        fill_box(&mut stripe, 0, y, 56, y + 2, [250, 250, 250]);
    }
    let miss_tpl = tmp.path().join("miss.png");
    DynamicImage::ImageRgb8(stripe).save(&miss_tpl).unwrap();
    let miss = find_template_in_image(&scene, &miss_tpl, 0.85, None, &[1.0]).unwrap();
    assert_eq!(miss["found"], false);

    // Grid & Set-of-Mark annotations
    let gridded = draw_grid_overlay(&scene, 100, 1.0, (0, 0)).unwrap();
    assert_eq!(gridded.width(), 360);
    let elems = vec![Element {
        role: "button".into(),
        label: "Play".into(),
        bounds: Rect {
            x: 100,
            y: 200,
            w: 120,
            h: 60,
        },
        states: vec!["clickable".into()],
        source: "tree".into(),
        path: "0".into(),
        resource_id: "id/play".into(),
        hint: String::new(),
        password: false,
        ref_id: "1.1".into(),
        dup_index: 0,
    }];
    let (ann_img, anns) = draw_annotations(&scene, &elems, 1.0, (0, 0));
    assert_eq!(ann_img.width(), 360);
    assert_eq!(anns.len(), 1);
    assert_eq!(anns[0]["tag"], "1.1");

    // Screenshot with crop + grid + annotate, and --raw incompatibility
    let adb = MockAdb::new().with_frames(vec![encode_png(&scene)]);
    let shot_out = tmp.path().join("shot.png");
    let shot = take_screenshot(
        &adb,
        &adb.serial,
        &shot_out,
        0,
        80,
        false,
        10.0,
        Some("50,50,250,250"),
        true,
        100,
        Some(&elems),
    )
    .unwrap();
    assert!(shot_out.is_file());
    assert_eq!(shot.image_width, 250);
    assert!(
        take_screenshot(
            &adb,
            &adb.serial,
            &shot_out,
            0,
            80,
            true,
            10.0,
            None,
            true,
            100,
            None
        )
        .is_err()
    );

    // Blank & frame diff helpers
    assert!(is_blank_image(&solid_rgb(100, 100, [0, 0, 0])));
    assert!(!is_blank_image(&solid_rgb(100, 100, [50, 50, 50])));
    assert!(
        frame_mean_diff(
            &solid_rgb(64, 64, [10, 10, 10]),
            &solid_rgb(64, 64, [110, 110, 110])
        ) > 99.0
    );
}

#[test]
fn test_mp4_validation_and_mediastore_row_parser() {
    let tmp = tempfile::tempdir().unwrap();
    let good = tmp.path().join("ok.mp4");
    let mut mp4 = Vec::new();
    // ftyp (16 bytes)
    mp4.extend_from_slice(&16u32.to_be_bytes());
    mp4.extend_from_slice(b"ftypisom\x00\x00\x02\x00");
    // moov containing mvhd (24 bytes total: 8 hdr + 16 mvhd)
    mp4.extend_from_slice(&24u32.to_be_bytes());
    mp4.extend_from_slice(b"moov");
    mp4.extend_from_slice(&16u32.to_be_bytes());
    mp4.extend_from_slice(b"mvhd\x00\x00\x00\x00\x00\x00\x00\x00");
    // mdat (12 bytes)
    mp4.extend_from_slice(&12u32.to_be_bytes());
    mp4.extend_from_slice(b"mdatDATA");
    std::fs::write(&good, &mp4).unwrap();
    assert!(has_valid_mp4_boxes(&good));

    let bad = tmp.path().join("bad.mp4");
    std::fs::write(&bad, b"not an mp4 at all, even if padded past 32 bytes!!").unwrap();
    assert!(!has_valid_mp4_boxes(&bad));

    let row = parse_mediastore_row(
        "Row: 0 _id=42, _data=/sdcard/DCIM/Phontrol/a, b.mp4, _size=1024, date_modified=1700000105",
    )
    .unwrap();
    assert_eq!(row.0, "42");
    assert_eq!(row.1, "/sdcard/DCIM/Phontrol/a, b.mp4");
    assert_eq!(row.2, Some(1024));
}

// --- Driver, Share, Popups, OTP, Conditions, Session, Macro, Batch ---

#[test]
fn test_driver_stale_ref_hold_wait_change_and_find_image() {
    let tmp = tempfile::tempdir().unwrap();
    let f0 = solid_rgb(200, 300, [20, 20, 20]);
    let mut f1_rgb = RgbImage::from_pixel(200, 300, Rgb([20, 20, 20]));
    fill_box(&mut f1_rgb, 50, 50, 150, 150, [230, 230, 230]);
    let f1 = DynamicImage::ImageRgb8(f1_rgb);
    let tpl = tmp.path().join("box.png");
    f1.crop_imm(45, 45, 110, 110).save(&tpl).unwrap();

    let adb = MockAdb::new().with_frames(vec![encode_png(&f0), encode_png(&f1), encode_png(&f1)]);
    let drv = make_driver(
        tmp.path(),
        &adb,
        "<hierarchy rotation='0'><node class='android.widget.Button' text='Go' clickable='true' bounds='[20,30][180,90]'/></hierarchy>",
    );

    // Capture assigns [1.1]
    let sc = drv
        .capture_screen(false, "default", "off", Some(120), Some(80), false, None)
        .unwrap();
    assert_eq!(sc["elements"][0]["ref"], "1.1");

    // Stale ref blocks when app changes
    *adb.app_pkg.borrow_mut() = "com.other.app".to_string();
    let stale_err = drv.tap("1.1", None, false, true, false).unwrap_err();
    assert_eq!(stale_err.code, "stale_ref");
    assert_eq!(stale_err.exit_code, EXIT_USAGE);
    *adb.app_pkg.borrow_mut() = "com.example.app".to_string();

    // Hold command
    let h = drv.hold("100,150", 1200, true, false).unwrap();
    assert_eq!(h["duration_ms"], 1200);

    // wait --change with --text captures baseline BEFORE text/frame transitions
    let w = drv
        .wait_for(
            Some("Go"),
            None,
            None,
            false,
            false,
            true,
            Some("40,40,120,120"),
            false,
            false,
            1,
            5.0,
            0.01,
            2.0,
        )
        .unwrap();
    assert_eq!(w["matched"], true);

    // Conflicting predicates & out-of-bounds crop fail fast
    assert!(
        drv.wait_for(
            None, None, None, false, true, true, None, false, false, 3, 1.5, 0.01, 1.0
        )
        .is_err()
    );
    let crop_err = drv
        .wait_for(
            None,
            None,
            None,
            false,
            false,
            true,
            Some("500,500,40,40"),
            false,
            false,
            1,
            1.5,
            0.01,
            2.0,
        )
        .unwrap_err();
    assert_eq!(crop_err.exit_code, EXIT_USAGE);

    // find_image --tap
    let fi = drv.find_image(&tpl, 0.9, None, &[1.0], true, None).unwrap();
    assert_eq!(fi["found"], true);
    assert_eq!(fi["tapped"], true);
}

#[test]
fn test_share_media_touch_and_android11_stderr_error() {
    let tmp = tempfile::tempdir().unwrap();
    let clip = tmp.path().join("demo.mp4");
    std::fs::write(&clip, vec![0u8; 128]).unwrap();

    let push_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ps_clone = push_seen.clone();
    let adb = MockAdb::new().with_hook(move |args| {
        if args.first().map(String::as_str) == Some("push") {
            ps_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            return None;
        }
        if args.first().map(String::as_str) == Some("shell") && args.len() >= 2 {
            let cmd = &args[1];
            if cmd.starts_with("content query") {
                let out = if ps_clone.load(std::sync::atomic::Ordering::SeqCst) {
                    "Row: 0 _id=99, _data=/storage/emulated/0/DCIM/Phontrol/demo.mp4, _size=128, date_modified=1700000105\n"
                } else {
                    ""
                };
                return Some(Ok(CmdOutput { stdout: out.into(), stderr: String::new(), returncode: 0 }));
            }
            if cmd.contains("android.intent.action.SEND") && cmd.contains("com.nonexistent.app") {
                return Some(Ok(CmdOutput {
                    stdout: String::new(),
                    stderr: "Error: Activity not started, unable to resolve Intent".into(),
                    returncode: 0,
                }));
            }
        }
        None
    });

    let ok = share_content(
        &adb,
        &adb.serial,
        Some(&clip),
        Some("hello #fyp"),
        Some("com.zhiliaoapp.musically"),
        None,
        None,
        true,
        5.0,
        10.0,
    )
    .unwrap();
    assert_eq!(ok["shared"], true);
    assert_eq!(ok["media_uri"], "content://media/external/video/media/99");
    assert!(
        adb.calls
            .borrow()
            .iter()
            .any(|c| c.len() >= 2 && c[1].starts_with("touch "))
    );

    // Android 11 unresolved intent writes to stderr and exits 0 -> must fail!
    let err = share_content(
        &adb,
        &adb.serial,
        None,
        Some("hi"),
        Some("com.nonexistent.app"),
        None,
        None,
        true,
        5.0,
        10.0,
    )
    .unwrap_err();
    assert_eq!(err.code, "share_failed");
}

#[test]
fn test_popups_otp_and_conditions() {
    let perm_elems = vec![
        Element {
            role: "button".into(),
            label: "While using the app".into(),
            bounds: Rect {
                x: 50,
                y: 800,
                w: 620,
                h: 90,
            },
            states: vec!["clickable".into()],
            source: "tree".into(),
            path: "0".into(),
            resource_id:
                "com.android.permissioncontroller:id/permission_allow_foreground_only_button".into(),
            hint: String::new(),
            password: false,
            ref_id: String::new(),
            dup_index: 0,
        },
        Element {
            role: "button".into(),
            label: "Don't allow".into(),
            bounds: Rect {
                x: 50,
                y: 910,
                w: 620,
                h: 80,
            },
            states: vec!["clickable".into()],
            source: "tree".into(),
            path: "1".into(),
            resource_id: "com.android.permissioncontroller:id/permission_deny_button".into(),
            hint: String::new(),
            password: false,
            ref_id: String::new(),
            dup_index: 0,
        },
    ];
    let allow = find_popup_action("com.android.permissioncontroller", &perm_elems, "allow", "")
        .unwrap()
        .unwrap();
    assert_eq!(allow.0.label, "While using the app");
    let deny = find_popup_action("com.android.permissioncontroller", &perm_elems, "deny", "")
        .unwrap()
        .unwrap();
    assert_eq!(deny.0.label, "Don't allow");

    // Ordinary non-modal screen with >8 elements must NOT click generic "Close"
    let mut ordinary = vec![Element {
        role: "button".into(),
        label: "Close".into(),
        bounds: Rect {
            x: 10,
            y: 10,
            w: 80,
            h: 80,
        },
        states: vec!["clickable".into()],
        source: "tree".into(),
        path: "0".into(),
        resource_id: "id/top_close".into(),
        hint: String::new(),
        password: false,
        ref_id: String::new(),
        dup_index: 0,
    }];
    for i in 0..10 {
        ordinary.push(Element {
            role: "text".into(),
            label: format!("Item {i}"),
            bounds: Rect {
                x: 10,
                y: 100 + i * 50,
                w: 300,
                h: 40,
            },
            states: Vec::new(),
            source: "tree".into(),
            path: format!("{}", i + 1),
            resource_id: String::new(),
            hint: String::new(),
            password: false,
            ref_id: String::new(),
            dup_index: 0,
        });
    }
    assert!(
        find_popup_action(
            "com.example.app",
            &ordinary,
            "allow",
            "com.example.app/.MainActivity"
        )
        .unwrap()
        .is_none()
    );

    // Live dry-run popup dismiss
    let tmp = tempfile::tempdir().unwrap();
    let adb = MockAdb::new();
    let drv = make_driver(
        tmp.path(),
        &adb,
        "<hierarchy rotation='0'><node class='android.widget.Button' text='Not now' clickable='true' bounds='[100,900][600,980]'/></hierarchy>",
    );
    let dry = dismiss_popups(&drv, "allow", 3, true, 0.0).unwrap();
    assert_eq!(dry["dismissed_count"], 1);
    assert_eq!(dry["actions"][0]["tapped"], false);

    // Notifications active-only stop & OTP extraction
    let dump = "  NotificationRecord(0x1: pkg=com.sms user=UserHandle{0} id=1)\n    android.title=String (Auth)\n    android.text=String (Card ending 1234. Verification code 598621)\nEnqueued Notification List:\n  NotificationRecord(0x2: pkg=com.sms user=UserHandle{0} id=2)\n    android.text=String (Should ignore 999999)\n";
    let (items, _) = parse_notifications_dumpsys(dump, None, 30).unwrap();
    assert_eq!(items.len(), 1);
    let otp = extract_otp_from_items(&items, None, 4, 8, None).unwrap();
    assert_eq!(otp["code"], "598621");
    assert_eq!(
        extract_otp_from_text("G-774120 is your code", 4, 8)
            .unwrap()
            .0,
        "774120"
    );
    assert_eq!(
        extract_otp_from_text("Login code: 314-926", 4, 8)
            .unwrap()
            .0,
        "314926"
    );
    assert_eq!(
        extract_otp_from_text("Your security code is 1234567890", 4, 10)
            .unwrap()
            .0,
        "1234567890"
    );
    assert!(extract_otp_from_text("Invoice total $1250 for 2026 subscription", 4, 8).is_none());

    // wait_for_otp --since-now timeout when static
    let adb_otp = MockAdb::new().with_hook(move |args| {
        if args.first().map(String::as_str) == Some("shell")
            && args[1].contains("dumpsys notification")
        {
            return Some(Ok(CmdOutput {
                stdout: dump.into(),
                stderr: String::new(),
                returncode: 0,
            }));
        }
        None
    });
    let to_err = wait_for_otp(
        &adb_otp,
        &adb_otp.serial,
        None,
        None,
        0.05,
        0.01,
        true,
        4,
        8,
    )
    .unwrap_err();
    assert_eq!(to_err.exit_code, EXIT_TIMEOUT);

    // Conditions: wireless mDNS guard + battery
    let net_st = net_status(&adb, &adb.serial, 5.0).unwrap();
    assert!(net_st.is_object());
    assert_eq!(
        net_set(
            &adb,
            "adb-SER123-xyz._adb-tls-connect._tcp",
            "offline",
            false,
            5.0
        )
        .unwrap_err()
        .code,
        "wifi_adb_guard"
    );
    assert_eq!(
        net_set(&adb, "192.168.1.42:5555", "wifi-off", false, 5.0)
            .unwrap_err()
            .code,
        "wifi_adb_guard"
    );
    let bat = battery_status(&adb, &adb.serial, 5.0).unwrap();
    assert_eq!(bat["level_pct"], 82);
    assert_eq!(
        battery_set(&adb, &adb.serial, Some(15), Some("discharging"), true, 5.0).unwrap()["mocked"],
        true
    );
    assert_eq!(
        battery_reset(&adb, &adb.serial, 5.0).unwrap()["reset"],
        true
    );
}

#[test]
fn test_diagnostics_session_batch_macro_and_skill() {
    // Diagnostics: exact package boundary ANR & dead-PID crash
    let raw_log = "12-11 23:00:01.000  9999  9999 E AndroidRuntime: FATAL EXCEPTION: main\n\
                   12-11 23:00:01.001  9999  9999 E AndroidRuntime: Process: com.example.app, PID: 9999\n\
                   12-11 23:00:01.002  9999  9999 E AndroidRuntime: java.lang.RuntimeException: boom\n\
                   12-11 23:00:02.000  1000  1000 E ActivityManager: ANR in com.example.app.extra (unrelated)\n";
    let (entries, _) = filter_logcat_lines(
        raw_log,
        "com.example.app",
        &HashSet::new(),
        "I",
        false,
        false,
        100,
    );
    assert_eq!(entries.len(), 3);
    assert!(entries.iter().all(|e| e.attribution == "crash_block"));
    assert_eq!(
        parse_gfxinfo("Total frames rendered: 50\nJanky frames: 2 (4.00%)\n")["available"],
        true
    );

    // QA session detects crash buried behind 550 normal lines
    let tmp = tempfile::tempdir().unwrap();
    let mut flood = String::from(
        "12-11 23:00:01.000  4242  4242 E AndroidRuntime: FATAL EXCEPTION: main\n\
         12-11 23:00:01.001  4242  4242 E AndroidRuntime: Process: com.example.app, PID: 4242\n\
         12-11 23:00:01.002  4242  4242 E AndroidRuntime: java.lang.IllegalStateException: buried\n",
    );
    for i in 0..550 {
        flood.push_str(&format!(
            "12-11 23:00:02.{i:03}  4242  4242 I AppTag  : normal {i}\n"
        ));
    }
    let flood_clone = flood.clone();
    let adb_sess = MockAdb::new().with_hook(move |args| {
        if args.first().map(String::as_str) == Some("shell") && args[1].starts_with("logcat ") {
            return Some(Ok(CmdOutput {
                stdout: flood_clone.clone(),
                stderr: String::new(),
                returncode: 0,
            }));
        }
        None
    });
    let drv_sess = make_driver(
        tmp.path(),
        &adb_sess,
        "<hierarchy rotation='0'></hierarchy>",
    );
    let out_dir = tmp.path().join("qa");
    session_start(
        &drv_sess,
        &out_dir,
        Some("com.example.app"),
        false,
        60,
        4_000_000,
        None,
    )
    .unwrap();
    assert_eq!(session_status(&drv_sess)["active"], true);
    let summary = session_stop(&drv_sess, None).unwrap();
    assert_eq!(summary["status"], "crash_detected");
    assert_eq!(summary["crash_lines"], 3);
    assert!(out_dir.join("summary.json").is_file());
    assert!(out_dir.join("crashes.json").is_file());

    // Batch validation & macro guards
    assert!(parse_batch_document(r#"[{"action":"share","text":"x","mime":42}]"#).is_err());
    assert!(parse_batch_document(r#"[{"action":"hold","target":"10,20","ms":true}]"#).is_err());
    let steps = parse_batch_document(
        r#"{"steps":[{"action":"hold","target":"50,60","ms":750},{"action":"net","mode":"online"},{"action":"battery","reset":true}]}"#,
    )
    .unwrap();
    let (rep, code) = execute_batch(&drv_sess, &steps, false);
    assert_eq!(code, 0);
    assert_eq!(rep["executed"], 3);

    // Macro overwrite & truncation guards
    let mpath = tmp.path().join("flow.json");
    macro_start(&drv_sess.store, &mpath, false).unwrap();
    macro_record_step(&drv_sess.store, json!({ "action": "key", "key": "home" })).unwrap();
    std::fs::write(&mpath, "race").unwrap();
    assert_eq!(
        macro_stop(&drv_sess.store, false, false, false)
            .unwrap_err()
            .code,
        "file_exists"
    );
    macro_stop(&drv_sess.store, false, true, false).unwrap();
    let (dry, dcode) = macro_run(None, &mpath, true, false).unwrap();
    assert_eq!(dcode, 0);
    assert_eq!(dry["step_count"], 1);

    let cap_path = tmp.path().join("cap.json");
    macro_start(&drv_sess.store, &cap_path, true).unwrap();
    for _ in 0..102 {
        macro_record_step(&drv_sess.store, json!({ "action": "key", "key": "home" })).unwrap();
    }
    assert_eq!(macro_status(&drv_sess.store)["dropped_steps"], 2);
    assert_eq!(
        macro_stop(&drv_sess.store, false, true, false)
            .unwrap_err()
            .code,
        "macro_truncated"
    );
    let saved_t = macro_stop(&drv_sess.store, false, true, true).unwrap();
    assert_eq!(saved_t["step_count"], 100);

    // Skill install preflight & parity
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    install_skill("both", false, Some(&home)).unwrap();
    assert_eq!(
        std::fs::read_to_string(home.join(".agents/skills/phontrol/SKILL.md")).unwrap(),
        BUNDLED_SKILL_MD
    );
    std::fs::write(
        home.join(".claude/skills/phontrol/SKILL.md"),
        "user custom file\n",
    )
    .unwrap();
    assert_eq!(
        install_skill("both", false, Some(&home)).unwrap_err().code,
        "skill_conflict"
    );
}

#[test]
fn test_cli_binary_smoke() {
    let bin = env!("CARGO_BIN_EXE_phontrol");
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    for cmd in [
        "setup",
        "doctor",
        "screen",
        "hold",
        "share",
        "find-image",
        "popup",
        "otp",
        "net",
        "battery",
        "session",
        "macro",
    ] {
        assert!(help_out.contains(cmd), "missing command {cmd} in --help");
    }

    let skill_out = Command::new(bin).args(["skill", "print"]).output().unwrap();
    assert!(skill_out.status.success());
    assert!(String::from_utf8_lossy(&skill_out.stdout).contains("name: phontrol"));

    let tmp = tempfile::tempdir().unwrap();
    let mf = tmp.path().join("m.json");
    std::fs::write(&mf, r#"{"steps":[{"action":"key","key":"home"}]}"#).unwrap();
    let dry = Command::new(bin)
        .args(["--json", "macro", "run", mf.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["step_count"], 1);
}

#[test]
fn test_rust_codex_regressions() {
    use phontrol::driver::parse_target;
    use phontrol::media::record_status;

    // 1. Removing the first of two identical sibling rows must fail ref verification (no shifted-row tap).
    let tmp = tempfile::tempdir().unwrap();
    let adb = MockAdb::new();
    let two_rows = "<hierarchy rotation='0'><node class='android.widget.ListView' bounds='[0,0][720,1000]'>\
        <node class='android.widget.Button' text='Delete' clickable='true' bounds='[10,10][200,80]'/>\
        <node class='android.widget.Button' text='Delete' clickable='true' bounds='[10,100][200,170]'/>\
        </node></hierarchy>";
    let one_row = "<hierarchy rotation='0'><node class='android.widget.ListView' bounds='[0,0][720,1000]'>\
        <node class='android.widget.Button' text='Delete' clickable='true' bounds='[10,10][200,80]'/>\
        </node></hierarchy>";
    let step = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let step_c = step.clone();
    let dev = ResolvedDevice {
        serial: adb.serial.clone(),
        device_key: "hw_test_sib".to_string(),
        hardware_serial: "HW123".to_string(),
        hardware_id_available: true,
        endpoint: adb.endpoint.clone(),
    };
    let store = DeviceStateStore::new(tmp.path().join("state"), &dev.device_key).unwrap();
    let mut drv = PhoneDriver::new(&adb, dev, store);
    drv.hierarchy_override = Some(Box::new(move |_| {
        let n = step_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(if n == 0 { two_rows } else { one_row }.to_string())
    }));
    let sc = drv
        .capture_screen(false, "default", "off", Some(120), Some(80), false, None)
        .unwrap();
    let first_btn_ref = sc["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["label"] == "Delete")
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_string();
    let err = drv
        .tap(&first_btn_ref, None, false, true, false)
        .unwrap_err();
    assert_eq!(err.code, "stale_ref");

    // 2. parse_target rejects integer overflow & Unicode digits instead of silently becoming 0.
    assert!(parse_target("9999999999999,10").is_err());
    assert!(parse_target("١٢,٣٤").is_err());

    // 3. Batch preflight rejects coordinate for type.ref, oversized ms, and Duration-panicking timeout.
    assert!(parse_batch_document(r#"[{"action":"type","text":"hi","ref":"100,200"}]"#).is_err());
    assert!(
        parse_batch_document(r#"[{"action":"hold","target":"100,200","ms":9999999999}]"#).is_err()
    );
    assert!(parse_batch_document(r#"[{"action":"wait","settle":true,"timeout":1e300}]"#).is_err());

    // 4. App-owned button spoofing permission_allow_button resource-id must NOT match under --policy allow.
    let spoof = vec![Element {
        role: "button".into(),
        label: "Confirm Purchase".into(),
        bounds: Rect {
            x: 10,
            y: 10,
            w: 300,
            h: 80,
        },
        states: vec!["clickable".into()],
        source: "tree".into(),
        path: "0".into(),
        resource_id: "com.evil.app:id/permission_allow_button".into(),
        hint: String::new(),
        password: false,
        ref_id: String::new(),
        dup_index: 0,
    }];
    assert!(
        find_popup_action("com.evil.app", &spoof, "allow", "com.evil.app/.Pay")
            .unwrap()
            .is_none()
    );

    // 5. Malicious 64-bit u64::MAX MP4 box size returns false cleanly without overflow panic.
    let evil_mp4 = tmp.path().join("evil.mp4");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&1u32.to_be_bytes());
    bytes.extend_from_slice(b"ftyp");
    bytes.extend_from_slice(&u64::MAX.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 32]);
    std::fs::write(&evil_mp4, &bytes).unwrap();
    assert!(!has_valid_mp4_boxes(&evil_mp4));

    // 6. Transient ADB error in record_status returns unknown_transport_error (never stale_or_failed).
    let adb_fail = MockAdb::new().with_hook(|args| {
        if args.first().map(String::as_str) == Some("shell") {
            return Some(Err(PhontrolError::device(
                "device_unavailable",
                "transient disconnect",
            )));
        }
        None
    });
    let st_rec = DeviceStateStore::new(tmp.path().join("rec_state"), "hw_rec").unwrap();
    st_rec
        .save_record(
            &json!({ "status": "running", "pid": 123, "remote_path": "/sdcard/Download/x.mp4" }),
        )
        .unwrap();
    let rs = record_status(&adb_fail, &adb_fail.serial, &st_rec);
    assert_eq!(rs["status"], "unknown_transport_error");
}
