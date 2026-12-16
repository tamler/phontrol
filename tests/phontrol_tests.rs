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
type SerialHook = Box<dyn Fn(Option<&str>, &[String]) -> Option<Result<CmdOutput>>>;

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
    serial_hook: Option<SerialHook>,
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
            serial_hook: None,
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

    fn with_serial_hook<F>(mut self, f: F) -> Self
    where
        F: Fn(Option<&str>, &[String]) -> Option<Result<CmdOutput>> + 'static,
    {
        self.serial_hook = Some(Box::new(f));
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
        serial: Option<&str>,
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
        if let Some(ref hook) = self.serial_hook
            && let Some(res) = hook(serial, &owned)
        {
            return res;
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
        full_text: String::new(),
        full_hint: String::new(),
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
            full_text: String::new(),
            full_hint: String::new(),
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
            full_text: String::new(),
            full_hint: String::new(),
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
        full_text: String::new(),
        full_hint: String::new(),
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
            full_text: String::new(),
            full_hint: String::new(),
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
    assert!(
        help.status.success(),
        "phontrol --help failed: status={:?} stderr={}",
        help.status,
        String::from_utf8_lossy(&help.stderr)
    );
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
        "mirror",
        "pixel",
        "diff-shot",
        "watch",
        "dashcam",
        "fleet",
        "call",
        "sms",
        "contacts",
        "msg",
        "browser",
        "tunnel",
        "mcp",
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
        full_text: String::new(),
        full_hint: String::new(),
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

#[test]
fn test_v050_tailscale_security_and_wifi() {
    use phontrol::adb::{classify_host_security, decode_shell_v2_stream, is_tailscale_ip};
    use std::io::Cursor;
    use std::time::{Duration, Instant};

    assert!(is_tailscale_ip("100.64.0.1"));
    assert!(is_tailscale_ip("100.100.42.9"));
    assert!(is_tailscale_ip("100.127.255.254"));
    assert!(!is_tailscale_ip("100.63.255.255"));
    assert!(!is_tailscale_ip("100.128.0.1"));
    assert!(!is_tailscale_ip("192.168.1.50"));
    assert!(!is_tailscale_ip("127.0.0.1"));

    assert_eq!(classify_host_security("127.0.0.1"), "loopback");
    assert_eq!(classify_host_security("localhost"), "loopback");
    assert_eq!(classify_host_security("::1"), "loopback");
    assert_eq!(classify_host_security("100.88.12.34"), "cgnat_or_tailscale");
    assert_eq!(classify_host_security("192.168.1.25"), "remote_unencrypted");

    // shell,v2 decoder: valid stdout + stderr + 1-byte exit packet
    let mut wire = Vec::new();
    wire.push(1);
    wire.extend_from_slice(&5u32.to_le_bytes());
    wire.extend_from_slice(b"hello");
    wire.push(2);
    wire.extend_from_slice(&3u32.to_le_bytes());
    wire.extend_from_slice(b"err");
    wire.push(3);
    wire.extend_from_slice(&1u32.to_le_bytes());
    wire.push(7);
    let out = decode_shell_v2_stream(
        &mut Cursor::new(wire),
        Instant::now() + Duration::from_secs(5),
        5.0,
        |_| {},
    )
    .unwrap();
    assert_eq!(out.stdout, "hello");
    assert_eq!(out.stderr, "err");
    assert_eq!(out.returncode, 7);

    // shell,v2 decoder: premature EOF without exit packet MUST fail (never return exit 0)
    let mut trunc = Vec::new();
    trunc.push(1);
    trunc.extend_from_slice(&2u32.to_le_bytes());
    trunc.extend_from_slice(b"ok");
    let err_eof = decode_shell_v2_stream(
        &mut Cursor::new(trunc),
        Instant::now() + Duration::from_secs(5),
        5.0,
        |_| {},
    )
    .unwrap_err();
    assert_eq!(err_eof.code, "adb_protocol_error");

    // shell,v2 decoder: 0-byte exit packet MUST fail (never coerce to 0)
    let mut bad_exit = Vec::new();
    bad_exit.push(3);
    bad_exit.extend_from_slice(&0u32.to_le_bytes());
    let err_exit = decode_shell_v2_stream(
        &mut Cursor::new(bad_exit),
        Instant::now() + Duration::from_secs(5),
        5.0,
        |_| {},
    )
    .unwrap_err();
    assert_eq!(err_exit.code, "adb_protocol_error");

    // wifi_enable --tailscale succeeds when tailscale0 has a 100.64/10 address
    let adb_ts = MockAdb::new().with_hook(|args| {
        if args.first().map(String::as_str) == Some("connect") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: format!(
                    "connected to {}\n",
                    args.get(1).cloned().unwrap_or_default()
                ),
                stderr: String::new(),
            }));
        }
        if args.first().map(String::as_str) == Some("shell") {
            let joined = args.join(" ");
            if joined.contains("getprop ro.serialno") {
                return Some(Ok(CmdOutput {
                    returncode: 0,
                    stdout: "HWTS\n".into(),
                    stderr: String::new(),
                }));
            }
            if joined.contains("tailscale0") {
                return Some(Ok(CmdOutput {
                    returncode: 0,
                    stdout: "12: tailscale0    inet 100.99.4.2/32 scope global tailscale0\n".into(),
                    stderr: String::new(),
                }));
            }
        }
        None
    });
    let dev = ResolvedDevice {
        serial: adb_ts.serial.clone(),
        device_key: "hw_ts".into(),
        hardware_serial: "HWTS".into(),
        hardware_id_available: true,
        endpoint: adb_ts.endpoint.clone(),
    };
    let res = adb_ts.wifi_enable(&dev, 5555, true).unwrap();
    assert_eq!(res["wifi_serial"], "100.99.4.2:5555");
    assert_eq!(res["transport_security"], "tailscale_interface_selected");
    assert_eq!(res["adbd_listener_exposure"], "0.0.0.0:5555");

    // wifi_enable --tailscale fails closed if tailscale0 is absent (even if cellular/wlan has CGNAT)
    let adb_lan = MockAdb::new().with_hook(|args| {
        if args.first().map(String::as_str) == Some("shell")
            && args.join(" ").contains("tailscale0")
        {
            return Some(Ok(CmdOutput {
                returncode: 1,
                stdout: String::new(),
                stderr: "Device \"tailscale0\" does not exist.\n".into(),
            }));
        }
        None
    });
    let err = adb_lan.wifi_enable(&dev, 5555, true).unwrap_err();
    assert_eq!(err.code, "tailscale_ip_not_found");
}

#[test]
fn test_v050_pixel_diff_shot_watch_and_dashcam() {
    use phontrol::dashcam::{DashcamConfig, run_dashcam};
    use phontrol::watch::{WatchSpec, diff_screenshots, inspect_pixel, run_watch};

    let tmp = tempfile::tempdir().unwrap();

    // Crop overflow (> u32::MAX) must be rejected cleanly
    assert_eq!(
        parse_crop_rect("4294967296,0,10,10", 100, 100)
            .unwrap_err()
            .code,
        "invalid_crop"
    );

    // Build two 100x100 PNGs: before = solid blue (10,20,200), after = blue + 10x10 red patch
    let img_a = image::RgbImage::from_pixel(100, 100, image::Rgb([10, 20, 200]));
    let mut img_b = img_a.clone();
    for y in 30..40 {
        for x in 40..50 {
            img_b.put_pixel(x, y, image::Rgb([240, 15, 20]));
        }
    }
    let before_p = tmp.path().join("before.png");
    let after_p = tmp.path().join("after.png");
    let diff_p = tmp.path().join("diff.png");
    img_a.save(&before_p).unwrap();
    img_b.save(&after_p).unwrap();

    let diff = diff_screenshots(&before_p, &after_p, Some(&diff_p), 10, None).unwrap();
    assert_eq!(diff["changed_pixels"], 100);
    assert_eq!(diff["total_pixels"], 10_000);
    assert_eq!(diff["diff_bbox"], json!([40, 30, 50, 40]));
    assert!(diff["mean_diff"].as_f64().unwrap() > 0.0);
    assert!(diff_p.is_file());

    // Subtle 1-channel change (delta=2) must still report non-zero mean_diff (no integer div truncation)
    let mut img_subtle = img_a.clone();
    for y in 0..100 {
        for x in 0..100 {
            img_subtle.put_pixel(x, y, image::Rgb([12, 20, 200]));
        }
    }
    let subtle_p = tmp.path().join("subtle.png");
    img_subtle.save(&subtle_p).unwrap();
    let sdiff = diff_screenshots(&before_p, &subtle_p, None, 1, None).unwrap();
    assert_eq!(sdiff["changed_pixels"], 10_000);
    assert!(sdiff["mean_diff"].as_f64().unwrap() > 0.6);

    // Encode after_p bytes for MockAdb screencap
    let png_bytes = std::fs::read(&after_p).unwrap();
    let adb = MockAdb::new().with_frames(vec![png_bytes.clone()]);
    let dev = ResolvedDevice {
        serial: adb.serial.clone(),
        device_key: "hw_watch".into(),
        hardware_serial: "HWW".into(),
        hardware_id_available: true,
        endpoint: adb.endpoint.clone(),
    };
    let store = DeviceStateStore::new(tmp.path().join("state"), &dev.device_key).unwrap();
    let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());

    // Pixel probe match & mismatch
    let px_ok = inspect_pixel(&drv, "45,35", 1, Some("#f00f14"), 5.0).unwrap();
    assert_eq!(px_ok["matched"], true);
    let px_bad = inspect_pixel(&drv, "5,5", 0, Some("#f00f14"), 5.0).unwrap();
    assert_eq!(px_bad["matched"], false);

    // Watch rejects blank text & infinite tolerance
    assert_eq!(
        run_watch(
            &drv,
            &WatchSpec {
                on_image: None,
                on_text: Some("   ".into()),
                on_color: None,
                use_ocr: false,
                crop: None,
                scales: "1.0".into(),
                threshold: 0.85,
                tolerance: 20.0,
                then_action: "none".into(),
                interval: 0.02,
                cooldown: 0.0,
                max_triggers: 1,
                timeout: 1.0,
            }
        )
        .unwrap_err()
        .code,
        "invalid_text"
    );
    assert_eq!(
        run_watch(
            &drv,
            &WatchSpec {
                on_image: None,
                on_text: None,
                on_color: Some("45,35=#f00f14".into()),
                use_ocr: false,
                crop: None,
                scales: "1.0".into(),
                threshold: 0.85,
                tolerance: f64::INFINITY,
                then_action: "none".into(),
                interval: 0.02,
                cooldown: 0.0,
                max_triggers: 1,
                timeout: 1.0,
            }
        )
        .unwrap_err()
        .code,
        "invalid_tolerance"
    );

    // Watch color trigger -> tap
    let wres = run_watch(
        &drv,
        &WatchSpec {
            on_image: None,
            on_text: None,
            on_color: Some("45,35=#f00f14".into()),
            use_ocr: false,
            crop: None,
            scales: "1.0".into(),
            threshold: 0.85,
            tolerance: 10.0,
            then_action: "tap".into(),
            interval: 0.02,
            cooldown: 0.0,
            max_triggers: 1,
            timeout: 3.0,
        },
    )
    .unwrap();
    assert_eq!(wres["triggers_count"], 1);
    assert_eq!(wres["triggers"][0]["trigger"], "color");
    assert!(
        adb.calls
            .borrow()
            .iter()
            .any(|c| c.iter().any(|a| a.contains("input") && a.contains("tap")))
    );

    // Watch image trigger
    let tmpl_p = tmp.path().join("red_patch.png");
    let patch = image::RgbImage::from_pixel(10, 10, image::Rgb([240, 15, 20]));
    patch.save(&tmpl_p).unwrap();
    let wimg = run_watch(
        &drv,
        &WatchSpec {
            on_image: Some(tmpl_p),
            on_text: None,
            on_color: None,
            use_ocr: false,
            crop: None,
            scales: "1.0".into(),
            threshold: 0.9,
            tolerance: 20.0,
            then_action: "none".into(),
            interval: 0.02,
            cooldown: 0.0,
            max_triggers: 1,
            timeout: 3.0,
        },
    )
    .unwrap();
    assert_eq!(wimg["triggers_count"], 1);
    assert_eq!(wimg["triggers"][0]["trigger"], "image");

    // Dashcam: --stop-on-crash requires --pkg
    let dash_out = tmp.path().join("dash_out");
    assert_eq!(
        run_dashcam(
            &drv,
            &dash_out,
            &DashcamConfig {
                pkg: None,
                buffer_secs: 2.0,
                duration_secs: 1.0,
                fps: 5.0,
                max_dim: 100,
                quality: 75,
                stop_on_crash: true,
            }
        )
        .unwrap_err()
        .code,
        "missing_pkg"
    );

    // Dashcam: early crash stop + stale frame cleanup
    let dash_adb = MockAdb::new().with_frames(vec![png_bytes]).with_hook(|args| {
        if args.join(" ").contains("logcat") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "12-12 09:00:01.000  1234  1234 E AndroidRuntime: FATAL EXCEPTION: main\n\
                         12-12 09:00:01.001  1234  1234 E AndroidRuntime: Process: com.demo.game, PID: 1234\n"
                    .into(),
                stderr: String::new(),
            }));
        }
        None
    });
    let dash_drv = PhoneDriver::new(&dash_adb, dev, store);
    std::fs::create_dir_all(dash_out.join("frames")).unwrap();
    std::fs::write(dash_out.join("frames/frame_9999.jpg"), b"stale").unwrap();
    let dres = run_dashcam(
        &dash_drv,
        &dash_out,
        &DashcamConfig {
            pkg: Some("com.demo.game".into()),
            buffer_secs: 2.0,
            duration_secs: 3.0,
            fps: 5.0,
            max_dim: 100,
            quality: 75,
            stop_on_crash: true,
        },
    )
    .unwrap();
    assert!(dres["ring_frames_saved"].as_u64().unwrap() >= 1);
    assert_eq!(dres["status"], "crash_detected");
    assert_eq!(dres["stopped_early_on_crash"], true);
    assert!(!dash_out.join("frames/frame_9999.jpg").exists());
    assert!(dash_out.join("summary.json").is_file());
    assert!(dash_out.join("timeline.json").is_file());
    assert!(dash_out.join("crashes.json").is_file());
}

#[test]
fn test_v050_mirror_fleet_and_mcp() {
    use phontrol::fleet::{resolve_fleet_serials, run_fleet_exec};
    use phontrol::mcp::{McpSession, handle_mcp_request};
    use phontrol::mirror::{
        MirrorConfig, is_loopback_origin, run_mirror_on_listener, run_mirror_server,
    };
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    // 1. Loopback origin strictness (blocks subdomain spoofing)
    assert!(is_loopback_origin("http://127.0.0.1"));
    assert!(is_loopback_origin("http://127.0.0.1:8787"));
    assert!(is_loopback_origin("http://localhost:3000"));
    assert!(is_loopback_origin("http://[::1]:8787"));
    assert!(!is_loopback_origin("http://127.0.0.1.evil.com"));
    assert!(!is_loopback_origin("http://localhost.evil.com:8787"));
    assert!(!is_loopback_origin("https://evil.example"));

    // 2. Mirror security: refuses non-loopback bind without allow_remote, enforces Host/token/Content-Type/bounds
    #[derive(Clone)]
    struct MirrorMockAdb {
        endpoint: AdbEndpoint,
        png: Vec<u8>,
    }
    impl AdbClient for MirrorMockAdb {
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
            let joined = args.join(" ");
            let stdout = if joined.contains("wm size") {
                "Physical size: 64x64\n".to_string()
            } else {
                String::new()
            };
            Ok(CmdOutput {
                stdout,
                stderr: String::new(),
                returncode: 0,
            })
        }
        fn run_bytes(
            &self,
            _args: &[&str],
            _serial: Option<&str>,
            _timeout_sec: f64,
        ) -> Result<Vec<u8>> {
            Ok(self.png.clone())
        }
        fn connect_device_tcp(
            &self,
            _serial: &str,
            _port: u16,
            _timeout_sec: f64,
        ) -> Result<TcpStream> {
            Err(PhontrolError::device("mock", "no tcp"))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let img = image::RgbImage::from_pixel(64, 64, image::Rgb([30, 60, 90]));
    let p = tmp.path().join("m.png");
    img.save(&p).unwrap();
    let png = std::fs::read(&p).unwrap();
    let endpoint = AdbEndpoint {
        host: "127.0.0.1".into(),
        port: 5037,
    };
    let mock = MirrorMockAdb {
        endpoint: endpoint.clone(),
        png,
    };
    let dev = ResolvedDevice {
        serial: "SER_MIRROR".into(),
        device_key: "hw_mirror".into(),
        hardware_serial: "HWM".into(),
        hardware_id_available: true,
        endpoint,
    };
    let store = DeviceStateStore::new(tmp.path().join("mstate"), &dev.device_key).unwrap();

    // Refuse non-loopback bind without allow_remote
    let remote_err = run_mirror_server(
        mock.clone(),
        dev.clone(),
        store.clone(),
        MirrorConfig {
            bind: "0.0.0.0".into(),
            port: 0,
            fps: 4,
            max_dim: 128,
            quality: 75,
            grid: false,
            grid_step: 200,
            interactive: false,
            allow_remote: false,
            duration_sec: Some(0.5),
            emit_ready_json: false,
        },
    )
    .unwrap_err();
    assert_eq!(remote_err.code, "remote_bind_disallowed");

    // Pre-bound listener + readiness channel (zero port-release race!)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let cfg = MirrorConfig {
        bind: "127.0.0.1".into(),
        port: 0,
        fps: 10,
        max_dim: 128,
        quality: 75,
        grid: false,
        grid_step: 200,
        interactive: true,
        allow_remote: false,
        duration_sec: Some(3.0),
        emit_ready_json: false,
    };
    let srv = std::thread::spawn(move || {
        run_mirror_on_listener(mock, dev, store, cfg, listener, Some(ready_tx))
    });
    let (port, token) = ready_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    // Allow first frame capture
    std::thread::sleep(std::time::Duration::from_millis(120));

    let http_req = |raw: &str| -> String {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        resp
    };

    // DNS rebinding Host rejected on GET /
    let rebind = http_req("GET / HTTP/1.1\r\nHost: evil.attacker:8787\r\n\r\n");
    assert!(rebind.starts_with("HTTP/1.1 403 Forbidden"));

    // Valid Host GET / includes frame-ancestors 'none'
    let idx = http_req(&format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
    assert!(idx.starts_with("HTTP/1.1 200 OK"));
    assert!(idx.contains("frame-ancestors 'none'"));

    // Interactive /tap rejects missing token (403)
    let no_tok = http_req(&format!(
        "POST /tap HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{{\"x\":10,\"y\":20}}"
    ));
    assert!(no_tok.starts_with("HTTP/1.1 403 Forbidden"));

    // Interactive /tap rejects wrong Origin port (403)
    let bad_orig = http_req(&format!(
        "POST /tap HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:9999\r\nX-Phontrol-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{{\"x\":10,\"y\":20}}"
    ));
    assert!(bad_orig.starts_with("HTTP/1.1 403 Forbidden"));

    // Interactive /tap rejects wrong Content-Type (415)
    let bad_ct = http_req(&format!(
        "POST /tap HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phontrol-Token: {token}\r\nContent-Type: text/plain\r\nContent-Length: 15\r\n\r\n{{\"x\":10,\"y\":20}}"
    ));
    assert!(bad_ct.starts_with("HTTP/1.1 415 Unsupported Media Type"));

    // Interactive /tap rejects out-of-bounds coords (400)
    let oob = http_req(&format!(
        "POST /tap HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phontrol-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{{\"x\":999,\"y\":999}}"
    ));
    assert!(oob.starts_with("HTTP/1.1 400 Bad Request"));

    // Interactive /tap succeeds with exact token + Origin + JSON + in-bounds coords (200)
    let ok_tap = http_req(&format!(
        "POST /tap HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Phontrol-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{{\"x\":10,\"y\":20}}"
    ));
    assert!(ok_tap.starts_with("HTTP/1.1 200 OK"));

    let summary = srv.join().unwrap().unwrap();
    assert!(summary["frames_captured"].as_u64().unwrap() >= 1);

    // 3. Fleet serial resolution, routing-override guard, recursive guard, and shared-output guard
    let adb_fleet = MockAdb::new().with_hook(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "List of devices attached\nSER123456789           device product:p model:Demo device:d transport_id:1\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });
    let list = resolve_fleet_serials(&adb_fleet, None).unwrap();
    assert_eq!(list, vec![adb_fleet.serial.clone()]);
    assert_eq!(
        resolve_fleet_serials(&adb_fleet, Some("offline-dev"))
            .unwrap_err()
            .code,
        "device_unavailable"
    );
    assert_eq!(
        run_fleet_exec(&list, &["fleet".into(), "status".into()], None, 5.0)
            .unwrap_err()
            .code,
        "recursive_fleet"
    );
    assert_eq!(
        run_fleet_exec(
            &list,
            &["wake".into(), "-s".into(), "OTHER".into()],
            None,
            5.0
        )
        .unwrap_err()
        .code,
        "forbidden_fleet_arg"
    );
    let two_phones = vec!["SER_A".to_string(), "SER_B".to_string()];
    assert_eq!(
        run_fleet_exec(
            &two_phones,
            &["shot".into(), "shared.png".into()],
            None,
            5.0
        )
        .unwrap_err()
        .code,
        "shared_output_conflict"
    );

    // 4. MCP JSON-RPC 2.0 & lifecycle strictness
    let mut sess = McpSession::default();

    // Non-object / array / missing jsonrpc -> -32600 Invalid Request
    let arr_err = handle_mcp_request(&mut sess, &json!([]), None, None, 5.0).unwrap();
    assert_eq!(arr_err["error"]["code"], -32600);
    let ver_err = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(ver_err["error"]["code"], -32600);

    // tools/list BEFORE initialize -> -32002
    let pre_init = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(pre_init["error"]["code"], -32002);

    // initialize
    let init = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "phontrol");

    let ping = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(ping["result"], json!({}));

    let tools = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert!(tools["result"]["tools"].as_array().unwrap().len() >= 15);

    // Unknown tool returns JSON-RPC -32602 BEFORE touching ADB
    let bad_tool = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "no_such_tool", "arguments": {}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(bad_tool["error"]["code"], -32602);

    // Wrong-typed argument (serial=123, policy=42) returns JSON-RPC -32602 BEFORE touching ADB
    let bad_arg = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "phontrol_popup_dismiss", "arguments": {"policy": 42}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(bad_arg["error"]["code"], -32602);

    let bad_ser = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "phontrol_tap", "arguments": {"target": "10,20", "serial": 123}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(bad_ser["error"]["code"], -32602);

    let unknown = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 7, "method": "nonexistent/method"}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);

    // Valid notification (no id) returns None
    assert!(
        handle_mcp_request(
            &mut sess,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            None,
            None,
            5.0,
        )
        .is_none()
    );
}

#[test]
fn test_v060_comms_call_sms_contacts_and_msg() {
    use phontrol::comms::{
        call_dial, call_place, call_status, contacts_list, msg_open_app, normalize_phone_number,
        parse_content_query_rows, percent_encode_query, sms_draft, sms_list, sms_send,
    };

    // Phone number normalization & MMI/USSD blocking
    assert_eq!(
        normalize_phone_number("+1 (555) 123-4567").unwrap(),
        "+15551234567"
    );
    assert_eq!(normalize_phone_number("555-0199").unwrap(), "5550199");
    assert_eq!(
        normalize_phone_number("*#*#4636#*#*").unwrap_err().code,
        "mmi_code_blocked"
    );
    assert_eq!(
        normalize_phone_number("555?body=evil").unwrap_err().code,
        "invalid_phone_number"
    );
    assert_eq!(percent_encode_query("hello #fyp!"), "hello%20%23fyp%21");

    // Multi-line & comma-containing content query parsing — does NOT treat a body line
    // starting with "Row: 0 ..." as a new record, and does NOT misread "Permission Denial" in body.
    let raw_sms = "\
Row: 0 _id=10, address=+15550001, date=1700000000000, type=1, read=1, body=Hello, world! Permission Denial inside body
Row: 0 fake injected line
Row: 1 _id=11, address=+15550002, date=1700000001000, type=2, read=1, body=NULL
";
    let rows =
        parse_content_query_rows(raw_sms, &["_id", "address", "date", "type", "read", "body"]);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]["body"],
        "Hello, world! Permission Denial inside body\nRow: 0 fake injected line"
    );
    assert_eq!(rows[1]["body"], "");

    // Mock telephony + SMS + contacts (including user_id=10 multi-user check)
    let adb = MockAdb::new().with_hook(move |args| {
        let joined = args.join(" ");
        if joined.contains("am get-current-user") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "10\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("get-role-holders") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "com.google.android.apps.messaging\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("dumpsys telephony.registry") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "mCallState=1\nmVoiceRegState=0(IN_SERVICE)\nmDataRegState=0(IN_SERVICE)\nmOperatorAlphaLong=T-Mobile US\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://sms/inbox") {
            assert!(joined.contains("--user 10"), "expected --user 10 in {joined}");
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: raw_sms.to_string(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://com.android.contacts/data/phones") {
            assert!(joined.contains("--user 10"), "expected --user 10 in {joined}");
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Row: 0 _id=1, display_name=Alice Smith, data1=+1 555-0100, starred=1\nRow: 1 _id=2, display_name=Alice Smith, data1=+15550100, starred=1\nRow: 2 _id=3, display_name=Bob, data1=+1 555-0200, starred=0\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });

    let st = call_status(&adb, &adb.serial, 5.0).unwrap();
    assert_eq!(st["call_state"], "ringing");
    assert_eq!(st["operator"], "T-Mobile US");

    // call place requires --confirm; call dial does not
    assert_eq!(
        call_place(&adb, &adb.serial, "+15550100", false)
            .unwrap_err()
            .code,
        "confirmation_required"
    );
    let placed = call_place(&adb, &adb.serial, "+15550100", true).unwrap();
    assert_eq!(placed["action"], "place");
    let dialed = call_dial(&adb, &adb.serial, "+15550100").unwrap();
    assert_eq!(dialed["action"], "dial");

    // sms list succeeds even when a message body contains "Permission Denial" (no inbox leak!)
    let inbox = sms_list(&adb, &adb.serial, "inbox", 10, Some("5550001")).unwrap();
    assert_eq!(inbox["count"], 1);
    assert_eq!(inbox["user_id"], 10);
    assert_eq!(inbox["messages"][0]["type"], "received");
    assert!(
        inbox["messages"][0]["body"]
            .as_str()
            .unwrap()
            .contains("Hello, world!")
    );

    // Real stderr Permission Denial returns clean diagnostic WITHOUT echoing stdout records
    let adb_denied = MockAdb::new().with_hook(|args| {
        if args.join(" ").contains("content://sms/inbox") {
            return Some(Ok(CmdOutput {
                returncode: 1,
                stdout: "SECRET_INBOX_RECORD".into(),
                stderr: "SecurityException: Permission Denial".into(),
            }));
        }
        None
    });
    let den_err = sms_list(&adb_denied, &adb_denied.serial, "inbox", 10, None).unwrap_err();
    assert_eq!(den_err.code, "provider_permission_denied");
    assert!(!den_err.message.contains("SECRET_INBOX_RECORD"));

    // contacts list deduplicates Alice and supports search
    let all_c = contacts_list(&adb, &adb.serial, None, 50).unwrap();
    assert_eq!(all_c["count"], 2);
    let search_c = contacts_list(&adb, &adb.serial, Some("bob"), 50).unwrap();
    assert_eq!(search_c["count"], 1);
    assert_eq!(search_c["contacts"][0]["name"], "Bob");

    // sms draft & sms send --confirm safety + foreground package/recipient/body verification
    let dr = sms_draft(&adb, &adb.serial, "+15550100", "Hi there").unwrap();
    assert_eq!(dr["action"], "draft");

    let tmp = tempfile::tempdir().unwrap();
    let dev = ResolvedDevice {
        serial: adb.serial.clone(),
        device_key: "hw_comms".into(),
        hardware_serial: "HWC".into(),
        hardware_id_available: true,
        endpoint: adb.endpoint.clone(),
    };
    let store = DeviceStateStore::new(tmp.path().join("cstate"), &dev.device_key).unwrap();
    // Wrong foreground app (com.example.app) must NOT tap Send!
    let mut drv_wrong = PhoneDriver::new(&adb, dev.clone(), store.clone());
    drv_wrong.hierarchy_override = Some(Box::new(|_| {
        Ok("<hierarchy rotation='0'><node class='android.widget.ImageButton' resource-id='com.google.android.apps.messaging:id/send_message_button_icon' content-desc='Send SMS' clickable='true' bounds='[600,1400][700,1500]'/></hierarchy>".into())
    }));
    assert_eq!(
        sms_send(&drv_wrong, "+15550100", "Hi", false)
            .unwrap_err()
            .code,
        "confirmation_required"
    );

    // Correct SMS role holder package + visible recipient + visible draft body + enabled clickable Send
    *adb.app_pkg.borrow_mut() = "com.google.android.apps.messaging".to_string();
    let mut drv = PhoneDriver::new(&adb, dev, store);
    drv.hierarchy_override = Some(Box::new(|_| {
        Ok("<hierarchy rotation='0'>\
            <node class='android.widget.TextView' text='+1 555-0100' bounds='[20,80][400,140]'/>\
            <node class='android.widget.EditText' text='Hi there' bounds='[20,1400][580,1500]'/>\
            <node class='android.widget.ImageButton' resource-id='com.google.android.apps.messaging:id/send_message_button_icon' content-desc='Send SMS' clickable='true' enabled='true' bounds='[600,1400][700,1500]'/>\
            </hierarchy>".into())
    }));
    let sent = sms_send(&drv, "+15550100", "Hi there", true).unwrap();
    assert_eq!(sent["action"], "send_tapped");
    assert_eq!(sent["tapped"], json!([650, 1450]));

    // WhatsApp requires E.164 international number; Telegram uses tg://resolve pinned to org.telegram.messenger
    assert_eq!(
        msg_open_app(&adb, &adb.serial, "whatsapp", "555-0100", "hi")
            .unwrap_err()
            .code,
        "invalid_e164"
    );
    let wa = msg_open_app(&adb, &adb.serial, "whatsapp", "+1 555-0100", "yo #1").unwrap();
    assert_eq!(wa["package"], "com.whatsapp");
    assert_eq!(wa["target"], "+15550100");
    let tg = msg_open_app(&adb, &adb.serial, "telegram", "@alice_dev", "hey").unwrap();
    assert_eq!(tg["package"], "org.telegram.messenger");
    assert_eq!(tg["target"], "@alice_dev");
}

#[test]
fn test_v060_browser_cdp_websocket_and_tunnel() {
    use phontrol::adb::validate_socket_name;
    use phontrol::browser::{
        DEFAULT_CHROME_SOCKET, browser_eval, browser_extract, browser_list_tabs, browser_open,
        compute_ws_accept, read_ws_frame, read_ws_frame_strict, run_cdp_bridge_on_listener,
        tunnel_add, tunnel_clear, tunnel_list, tunnel_remove, validate_http_url,
    };
    use std::io::{Cursor, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    // Socket name validation: rejects whitespace & > 107 bytes
    assert!(validate_socket_name("chrome_devtools_remote").is_ok());
    assert!(validate_socket_name(" chrome_devtools_remote").is_err());
    assert!(validate_socket_name(&"a".repeat(108)).is_err());

    // URL scheme validation & normalization (requires host, normalizes uppercase scheme, blocks file/js)
    assert_eq!(
        validate_http_url("HTTPS://example.com/path?a=1").unwrap(),
        "https://example.com/path?a=1"
    );
    assert!(validate_http_url("https://").is_err());
    assert!(validate_http_url("https:///only-path").is_err());
    assert!(validate_http_url("file:///etc/passwd").is_err());
    assert!(validate_http_url("javascript:alert(1)").is_err());

    // RFC 6455 test vector for Sec-WebSocket-Accept (RFC 6455 §1.3)
    assert_eq!(
        compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    // Strict WebSocket frame reader rejects masked server frames & RSV bits
    let masked_srv_frame = vec![0x81, 0x82, 0x11, 0x22, 0x33, 0x44, 0x70, 0x4b];
    assert_eq!(
        read_ws_frame_strict(
            &mut Cursor::new(masked_srv_frame),
            Some(false),
            Instant::now() + Duration::from_secs(2),
            &mut |_| {},
        )
        .unwrap_err()
        .code,
        "ws_protocol_error"
    );

    // Spin up a real local mock Chrome DevTools HTTP + RFC 6455 WebSocket server!
    let cdp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    let _ = cdp_listener.set_nonblocking(true);
    let stop_mock = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_c = stop_mock.clone();

    let mock_cdp_srv = std::thread::spawn(move || {
        while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
            match cdp_listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                    // Read bounded HTTP request headers until \r\n\r\n (handles split TCP writes!)
                    let mut req_bytes = Vec::new();
                    let mut b = [0u8; 256];
                    while !req_bytes.windows(4).any(|w| w == b"\r\n\r\n") && req_bytes.len() < 4096
                    {
                        match s.read(&mut b) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => req_bytes.extend_from_slice(&b[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&req_bytes);
                    if req.starts_with("GET /json/list ") {
                        let body = json!([
                            {
                                "id": "TAB1",
                                "type": "page",
                                "title": "Demo Mobile Page",
                                "url": "https://example.com/mobile",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{cdp_port}/devtools/page/TAB1")
                            },
                            {
                                "id": "TAB_BAD_ACCEPT",
                                "type": "page",
                                "title": "Bad Handshake Tab",
                                "url": "https://example.com/bad",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{cdp_port}/devtools/page/TAB_BAD_ACCEPT")
                            }
                        ])
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = s.write_all(resp.as_bytes());
                    } else if req.starts_with("GET /devtools/page/TAB_BAD_ACCEPT ") {
                        // Deliberately send invalid Sec-WebSocket-Accept to verify client rejects it!
                        let _ = s.write_all(
                            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: dummy\r\n\r\n",
                        );
                    } else if req.starts_with("GET /devtools/page/TAB1 ") {
                        let ws_key = req
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("sec-websocket-key")
                                    .then(|| v.trim().to_string())
                            })
                            .unwrap_or_default();
                        let accept = compute_ws_accept(&ws_key);
                        let hdr = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        if let Ok((_, _, payload)) = read_ws_frame(&mut s) {
                            let cmd: serde_json::Value =
                                serde_json::from_slice(&payload).unwrap_or_default();
                            let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                            let val = if expr.contains("innerText") {
                                json!({"title": "Demo Mobile Page", "url": "https://example.com/mobile", "content": "Hello from real mobile Chrome!", "total_chars": 30, "truncated": false})
                            } else if expr.contains("outerHTML") {
                                json!({"title": "Demo Mobile Page", "url": "https://example.com/mobile", "content": "<html><body>Hi</body></html>", "total_chars": 28, "truncated": false})
                            } else {
                                json!(42)
                            };
                            let reply = json!({
                                "id": 1,
                                "result": { "result": { "type": "object", "value": val } }
                            })
                            .to_string();
                            let rb = reply.as_bytes();
                            let mut frame = Vec::new();
                            frame.push(0x81);
                            if rb.len() <= 125 {
                                frame.push(rb.len() as u8);
                            } else {
                                frame.push(126);
                                frame.extend_from_slice(&(rb.len() as u16).to_be_bytes());
                            }
                            frame.extend_from_slice(rb);
                            let _ = s.write_all(&frame);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    type RecordedRunLog = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, Vec<String>)>>>;
    #[derive(Clone)]
    struct CdpMockAdb {
        endpoint: AdbEndpoint,
        cdp_port: u16,
        recorded_runs: RecordedRunLog,
    }
    impl AdbClient for CdpMockAdb {
        fn endpoint(&self) -> &AdbEndpoint {
            &self.endpoint
        }
        fn run(
            &self,
            args: &[&str],
            serial: Option<&str>,
            _timeout_sec: f64,
            _check: bool,
        ) -> Result<CmdOutput> {
            self.recorded_runs.lock().unwrap().push((
                serial.map(ToString::to_string),
                args.iter().map(|s| (*s).to_string()).collect(),
            ));
            let stdout = if args == ["reverse", "--list"] {
                "host-1 tcp:3000 tcp:3000\n".to_string()
            } else {
                "Starting: Intent { act=android.intent.action.VIEW }\n".to_string()
            };
            Ok(CmdOutput {
                stdout,
                stderr: String::new(),
                returncode: 0,
            })
        }
        fn run_bytes(
            &self,
            _args: &[&str],
            _serial: Option<&str>,
            _timeout_sec: f64,
        ) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
        fn connect_device_tcp(
            &self,
            _serial: &str,
            _port: u16,
            _timeout_sec: f64,
        ) -> Result<TcpStream> {
            Err(PhontrolError::device("mock", "unused"))
        }
        fn connect_device_localabstract(
            &self,
            _serial: &str,
            _socket_name: &str,
            _timeout_sec: f64,
        ) -> Result<TcpStream> {
            TcpStream::connect(("127.0.0.1", self.cdp_port))
                .map_err(|e| PhontrolError::device("mock_connect", e.to_string()))
        }
    }

    let cdp_adb = CdpMockAdb {
        endpoint: AdbEndpoint {
            host: "127.0.0.1".into(),
            port: 5037,
        },
        cdp_port,
        recorded_runs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };

    // browser open, tabs, eval, text, html + reject NaN timeout + reject dummy Sec-WebSocket-Accept
    let opened = browser_open(&cdp_adb, "SER1", "https://example.com/mobile", None).unwrap();
    assert_eq!(opened["package"], "com.android.chrome");

    assert_eq!(
        browser_list_tabs(&cdp_adb, "SER1", DEFAULT_CHROME_SOCKET, f64::NAN)
            .unwrap_err()
            .code,
        "invalid_timeout"
    );

    let tabs = browser_list_tabs(&cdp_adb, "SER1", DEFAULT_CHROME_SOCKET, 5.0).unwrap();
    assert_eq!(tabs["count"], 2);
    assert_eq!(tabs["tabs"][0]["id"], "TAB1");

    // Invalid Sec-WebSocket-Accept ("dummy") MUST fail handshake!
    assert_eq!(
        browser_eval(
            &cdp_adb,
            "SER1",
            "1 + 1",
            Some("TAB_BAD_ACCEPT"),
            DEFAULT_CHROME_SOCKET,
            5.0,
        )
        .unwrap_err()
        .code,
        "ws_handshake_failed"
    );

    let ev = browser_eval(
        &cdp_adb,
        "SER1",
        "40 + 2",
        Some("TAB1"),
        DEFAULT_CHROME_SOCKET,
        5.0,
    )
    .unwrap();
    assert_eq!(ev["value"], 42);

    // browser_extract returns ONLY bounded `content` (no leaked `value` field)
    let txt = browser_extract(
        &cdp_adb,
        "SER1",
        "text",
        Some("TAB1"),
        DEFAULT_CHROME_SOCKET,
        5000,
        5.0,
    )
    .unwrap();
    assert_eq!(txt["content"], "Hello from real mobile Chrome!");
    assert!(txt.get("value").is_none());

    let html = browser_extract(
        &cdp_adb,
        "SER1",
        "html",
        Some("TAB1"),
        DEFAULT_CHROME_SOCKET,
        5000,
        5.0,
    )
    .unwrap();
    assert_eq!(html["content"], "<html><body>Hi</body></html>");

    // Loopback CDP TCP bridge: blocks DNS-rebinding Host (403), forwards valid Host (split writes!)
    let bridge_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (rtx, rrx) = std::sync::mpsc::channel();
    let adb_clone = cdp_adb.clone();
    let bridge_h = std::thread::spawn(move || {
        run_cdp_bridge_on_listener(
            adb_clone,
            "SER1".into(),
            DEFAULT_CHROME_SOCKET.into(),
            Some(0.8),
            bridge_listener,
            Some(rtx),
        )
    });
    let bridge_port = rrx.recv_timeout(Duration::from_secs(3)).unwrap();

    // DNS rebinding Host rejected with 403
    let mut bad_s = TcpStream::connect(("127.0.0.1", bridge_port)).unwrap();
    bad_s
        .write_all(b"GET /json/list HTTP/1.1\r\nHost: evil.attacker:9222\r\n\r\n")
        .unwrap();
    let mut bad_resp = String::new();
    let _ = bad_s.read_to_string(&mut bad_resp);
    assert!(bad_resp.starts_with("HTTP/1.1 403 Forbidden"));

    // Valid Host split across two TCP writes succeeds end-to-end
    let mut cli_s = TcpStream::connect(("127.0.0.1", bridge_port)).unwrap();
    cli_s.write_all(b"GET /json/list HTTP/1.1\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    cli_s
        .write_all(format!("Host: 127.0.0.1:{bridge_port}\r\nConnection: close\r\n\r\n").as_bytes())
        .unwrap();
    let mut bridge_resp = String::new();
    let _ = cli_s.read_to_string(&mut bridge_resp);
    assert!(bridge_resp.contains("Demo Mobile Page"));
    let bridge_res = bridge_h.join().unwrap().unwrap();
    assert!(bridge_res["connections_handled"].as_u64().unwrap() >= 2);

    stop_mock.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = mock_cdp_srv.join();

    // Reverse tunnel: requires --allow-wildcard, uses --no-rebind by default, verifies serial & args
    assert_eq!(
        tunnel_add(&cdp_adb, "SER1", 3000, 3000, false, false)
            .unwrap_err()
            .code,
        "wildcard_exposure_confirmation_required"
    );
    let t_add = tunnel_add(&cdp_adb, "SER1", 3000, 3000, false, true).unwrap();
    assert_eq!(t_add["device_port"], 3000);
    let t_list = tunnel_list(&cdp_adb, "SER1").unwrap();
    assert_eq!(t_list["count"], 1);
    let t_rm = tunnel_remove(&cdp_adb, "SER1", 3000).unwrap();
    assert_eq!(t_rm["removed"], "tcp:3000");
    let t_clr = tunnel_clear(&cdp_adb, "SER1").unwrap();
    assert_eq!(t_clr["cleared"], true);

    let runs = cdp_adb.recorded_runs.lock().unwrap();
    assert!(runs.iter().any(|(ser, a)| {
        ser.as_deref() == Some("SER1")
            && a == &vec![
                "reverse".to_string(),
                "--no-rebind".to_string(),
                "tcp:3000".to_string(),
                "tcp:3000".to_string(),
            ]
    }));
}

#[test]
fn test_v070_digest_interactive_screen_fill_and_after() {
    use phontrol::cli::maybe_attach_after;
    use phontrol::digest::{
        DigestOptions, format_digest_text, parse_pkg_filters, run_digest, run_digest_follow,
    };
    use phontrol::driver::parse_field_assignment;
    use phontrol::fleet::{run_fleet_exec, sanitize_fleet_command_args};
    use phontrol::mcp::{McpSession, handle_mcp_request};
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. Stateful `digest`: grouping by app, SMS delta, health alerts, --peek, --redact, --reset, --follow
    let notif_dump = Rc::new(RefCell::new(
        "\
NotificationRecord(0x1: pkg=com.twitter.android user=UserHandle{0} id=101 tag=null)
  extras={
    android.title=String (Alice mentioned you)
    android.text=String (Check out phontrol!)
  }
NotificationRecord(0x2: pkg=com.whatsapp user=UserHandle{0} id=201 tag=null)
  extras={
    android.title=String (Bob)
    android.text=String (See you at 5)
  }
"
        .to_string(),
    ));
    let sms_dump = Rc::new(RefCell::new(
        "Row: 0 _id=10, address=+15550001, date=1700000000000, type=1, read=0, body=Code 123456\n"
            .to_string(),
    ));
    let notif_ref = notif_dump.clone();
    let sms_ref = sms_dump.clone();

    let adb = MockAdb::new().with_hook(move |args| {
        let joined = args.join(" ");
        if joined.contains("dumpsys notification") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: notif_ref.borrow().clone(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://sms/inbox") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: sms_ref.borrow().clone(),
                stderr: String::new(),
            }));
        }
        if joined.contains("dumpsys battery") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "level: 12\nscale: 100\ntemperature: 435\nstatus: 3\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("settings get global wifi_on") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "0\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("settings get global mobile_data") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "0\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("dumpsys telephony.registry") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "mCallState=0\nmVoiceRegState=0(IN_SERVICE)\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });

    let tmp = tempfile::tempdir().unwrap();
    let store = DeviceStateStore::new(tmp.path().join("dstate"), "hw_digest").unwrap();

    // Reject path-traversal cursor name, empty --pkg filter, and --reset + --peek up front
    let bad_opts = DigestOptions {
        cursor: "../evil".into(),
        ..DigestOptions::default()
    };
    assert_eq!(
        run_digest(&adb, &adb.serial, &store, &bad_opts, 5.0)
            .unwrap_err()
            .code,
        "invalid_cursor"
    );
    assert_eq!(
        parse_pkg_filters(Some(" , ")).unwrap_err().code,
        "invalid_pkg_filter"
    );
    assert_eq!(
        run_digest(
            &adb,
            &adb.serial,
            &store,
            &DigestOptions {
                reset: true,
                peek: true,
                ..DigestOptions::default()
            },
            5.0,
        )
        .unwrap_err()
        .code,
        "conflicting_flags"
    );

    // Pagination test (High #1): max_items=1 delivers 1 notif + 1 SMS without dropping the rest!
    let page_opts = DigestOptions {
        since_last: true,
        cursor: "paged_loop".into(),
        max_items: 1,
        ..DigestOptions::default()
    };
    let p1 = run_digest(&adb, &adb.serial, &store, &page_opts, 5.0).unwrap();
    assert_eq!(p1["notifications_count"], 1);
    assert_eq!(p1["notifications_more_pending"], true);
    assert_eq!(p1["sms_count"], 1);
    let p2 = run_digest(&adb, &adb.serial, &store, &page_opts, 5.0).unwrap();
    assert_eq!(p2["notifications_count"], 1);
    assert_eq!(p2["notifications_more_pending"], false);
    assert_eq!(p2["sms_count"], 0);
    let p3 = run_digest(&adb, &adb.serial, &store, &page_opts, 5.0).unwrap();
    assert_eq!(p3["has_updates"], false);

    // Corrupt cursor fails closed instead of silently overwriting history
    let corrupt_path = store.digest_path("corrupt_cur").unwrap();
    std::fs::write(&corrupt_path, "{broken json").unwrap();
    assert_eq!(
        run_digest(
            &adb,
            &adb.serial,
            &store,
            &DigestOptions {
                since_last: true,
                cursor: "corrupt_cur".into(),
                ..DigestOptions::default()
            },
            5.0,
        )
        .unwrap_err()
        .code,
        "corrupt_cursor"
    );

    // First rollup: captures both apps, 1 SMS, and 3 health alerts
    let opts = DigestOptions {
        since_last: true,
        cursor: "inbox_loop".into(),
        ..DigestOptions::default()
    };
    let d1 = run_digest(&adb, &adb.serial, &store, &opts, 5.0).unwrap();
    assert_eq!(d1["has_updates"], true);
    assert_eq!(d1["notifications_count"], 2);
    assert_eq!(d1["sms_count"], 1);
    assert!(d1["by_app"]["com.twitter.android"].is_array());
    assert!(d1["by_app"]["com.whatsapp"].is_array());
    let alerts: Vec<&str> = d1["health_alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(alerts.contains(&"low_battery:12%"));
    assert!(alerts.contains(&"high_temp:43.5C"));
    assert!(alerts.contains(&"network_offline"));

    // Second call with --since-last returns compact idle summary
    let d2 = run_digest(&adb, &adb.serial, &store, &opts, 5.0).unwrap();
    assert_eq!(d2["has_updates"], false);
    assert_eq!(d2["notifications_count"], 0);
    assert_eq!(d2["sms_count"], 0);
    assert_eq!(
        format_digest_text(&d2),
        "no new updates (bat=12% wifi=off call=idle)"
    );

    // Inject 1 new X notification + 1 new SMS; --peek reads them WITHOUT advancing cursor
    notif_dump.borrow_mut().push_str(
        "NotificationRecord(0x3: pkg=com.twitter.android user=UserHandle{0} id=102 tag=null)\n  extras={\n    android.title=String (New Reply)\n    android.text=String (Ship v0.7.0!)\n  }\n",
    );
    sms_dump.borrow_mut().push_str(
        "Row: 1 _id=11, address=+15550002, date=1700000005000, type=1, read=0, body=Secret OTP 9999\n",
    );

    let peek_opts = DigestOptions {
        peek: true,
        redact: true,
        ..opts.clone()
    };
    let d_peek = run_digest(&adb, &adb.serial, &store, &peek_opts, 5.0).unwrap();
    assert_eq!(d_peek["has_updates"], true);
    assert_eq!(d_peek["cursor_updated"], false);
    assert_eq!(d_peek["notifications_count"], 1);
    assert_eq!(d_peek["sms_count"], 1);
    assert!(
        d_peek["by_app"]["com.twitter.android"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("<redacted ")
    );
    assert!(
        d_peek["sms"][0]["body"]
            .as_str()
            .unwrap()
            .starts_with("<redacted ")
    );
    assert_eq!(d_peek["sms"][0]["address"], "<redacted>");

    // Non-peek call still sees the exact same 1 new notification + 1 new SMS, then advances cursor
    let d3 = run_digest(&adb, &adb.serial, &store, &opts, 5.0).unwrap();
    assert_eq!(d3["has_updates"], true);
    assert_eq!(d3["cursor_updated"], true);
    assert_eq!(d3["notifications_count"], 1);
    assert_eq!(d3["sms_count"], 1);
    assert_eq!(
        d3["by_app"]["com.twitter.android"][0]["text"],
        "Ship v0.7.0!"
    );

    // Package filter + --reset replays only com.whatsapp
    let reset_opts = DigestOptions {
        since_last: true,
        cursor: "inbox_loop".into(),
        reset: true,
        pkg_filters: parse_pkg_filters(Some("com.whatsapp")).unwrap(),
        include_sms: false,
        ..DigestOptions::default()
    };
    let d_reset = run_digest(&adb, &adb.serial, &store, &reset_opts, 5.0).unwrap();
    assert_eq!(d_reset["cursor_reset"], true);
    assert_eq!(d_reset["notifications_count"], 1);
    assert!(d_reset["by_app"].get("com.twitter.android").is_none());
    assert!(d_reset["by_app"].get("com.whatsapp").is_some());

    // --follow rejects --peek, and appends JSONL events with strict 0600 perms to --out
    let follow_out = tmp.path().join("digest_events.jsonl");
    assert_eq!(
        run_digest_follow(
            &adb,
            &adb.serial,
            &store,
            &peek_opts,
            0.2,
            Some(0.3),
            Some(&follow_out),
            true,
            5.0,
        )
        .unwrap_err()
        .code,
        "conflicting_flags"
    );
    let follow_opts = DigestOptions {
        cursor: "follow_test".into(),
        ..DigestOptions::default()
    };
    let fsum = run_digest_follow(
        &adb,
        &adb.serial,
        &store,
        &follow_opts,
        0.2,
        Some(0.35),
        Some(&follow_out),
        true,
        5.0,
    )
    .unwrap();
    assert!(fsum["polls"].as_u64().unwrap() >= 1);
    assert_eq!(fsum["events_emitted"], 1);
    assert_eq!(fsum["failed_polls"], 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&follow_out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let written = std::fs::read_to_string(&follow_out).unwrap();
    assert_eq!(written.lines().count(), 1);
    let parsed_line: serde_json::Value =
        serde_json::from_str(written.lines().next().unwrap()).unwrap();
    assert_eq!(parsed_line["has_updates"], true);

    // 2. `screen --interactive` filtering & safe mode-switch diff fallback
    let dev = ResolvedDevice {
        serial: adb.serial.clone(),
        device_key: "hw_screen_i".into(),
        hardware_serial: "HWSI".into(),
        hardware_id_available: true,
        endpoint: adb.endpoint.clone(),
    };
    let sstore = DeviceStateStore::new(tmp.path().join("sstate"), &dev.device_key).unwrap();
    let mut drv = PhoneDriver::new(&adb, dev.clone(), sstore.clone());
    drv.hierarchy_override = Some(Box::new(|_| {
        Ok("<hierarchy rotation='0'>\
            <node class='android.widget.TextView' text='Static Header' clickable='false' bounds='[20,40][600,100]'/>\
            <node class='android.widget.TextView' text='Decorative Subtitle' clickable='false' bounds='[20,110][600,160]'/>\
            <node class='android.widget.TextView' text='Hold Menu' clickable='false' long-clickable='true' bounds='[20,165][600,195]'/>\
            <node class='android.widget.EditText' resource-id='com.demo:id/username' hint='Username' clickable='true' focusable='true' enabled='true' bounds='[20,200][700,280]'/>\
            <node class='android.widget.Button' text='Continue' clickable='true' enabled='true' bounds='[20,320][700,400]'/>\
            </hierarchy>".into())
    }));

    let interactive_screen = drv
        .capture_screen_with_options(false, "main", "off", Some(120), Some(80), false, None, true)
        .unwrap();
    assert_eq!(interactive_screen["interactive_only"], true);
    let rendered_i = interactive_screen["rendered"].as_str().unwrap();
    assert!(!rendered_i.contains("Static Header"));
    assert!(!rendered_i.contains("Decorative Subtitle"));
    assert!(rendered_i.contains("Hold Menu"));
    assert!(rendered_i.contains("Continue"));
    assert!(rendered_i.contains("Username"));

    // `--after` preserves interactive_only baseline from session "main" AND strips bloated elements on no_change
    let mut after_res = json!({ "x": 360, "y": 360 });
    let mut after_msg = "tapped 1.4 @360,360".to_string();
    maybe_attach_after(&drv, &mut after_res, &mut after_msg, true, 0, "main").unwrap();
    assert_eq!(after_res["action_completed"], true);
    assert_eq!(after_res["after"]["mode"], "no_change");
    assert_eq!(after_res["after"]["interactive_only"], true);
    assert!(after_res["after"].get("elements").is_none());

    // `--after` never hides a completed action if observation fails (High #5)
    let mut err_drv = PhoneDriver::new(&adb, dev.clone(), sstore.clone());
    err_drv.hierarchy_override = Some(Box::new(|_| {
        Err(PhontrolError::device(
            "dump_failed",
            "simulated uiautomator error",
        ))
    }));
    let mut err_res = json!({ "x": 10, "y": 20 });
    let mut err_msg = "tapped 10,20 @10,20".to_string();
    maybe_attach_after(&err_drv, &mut err_res, &mut err_msg, true, 0, "main").unwrap();
    assert_eq!(err_res["action_completed"], true);
    assert_eq!(err_res["after_error"]["code"], "dump_failed");
    assert!(err_msg.contains("action completed"));

    // Switching from interactive_only=true to false with diff=true cleanly falls back to "full"
    let switched_full = drv
        .capture_screen_with_options(true, "main", "off", Some(120), Some(80), false, None, false)
        .unwrap();
    assert_eq!(switched_full["mode"], "full");
    assert_eq!(switched_full["interactive_only"], false);
    assert!(
        switched_full["rendered"]
            .as_str()
            .unwrap()
            .contains("Static Header")
    );

    // 3. `fill` form preflight fail-closed + no secret echo + happy-path multi-field + submit identity
    assert_eq!(
        parse_field_assignment("Email=hi=there@example.com").unwrap(),
        ("Email".to_string(), "hi=there@example.com".to_string())
    );
    let bad_parse = parse_field_assignment("=SUPER_SECRET_PASSWORD").unwrap_err();
    assert_eq!(bad_parse.code, "invalid_field");
    assert!(!bad_parse.message.contains("SUPER_SECRET_PASSWORD"));
    assert_eq!(
        sanitize_fleet_command_args(&[
            "fill".into(),
            "--field".into(),
            "Password=TOP_SECRET".into(),
            "--field=Token=ABC123".into(),
        ]),
        vec![
            "fill",
            "--field",
            "Password=<redacted>",
            "--field=Token=<redacted>",
        ]
    );

    let submit_enabled = Rc::new(RefCell::new(false));
    let submit_enabled_c = submit_enabled.clone();
    let fill_adb = MockAdb::new().with_hook(move |args| {
        let joined = args.join(" ");
        if joined.contains("ime list -a -s") || joined.contains("default_input_method") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "com.github.uiautomator2/.AdbKeyboard\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("ADB_KEYBOARD_INPUT_TEXT") {
            *submit_enabled_c.borrow_mut() = true;
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Broadcast completed: result=-1\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });
    let fstore = DeviceStateStore::new(tmp.path().join("fstate"), "hw_fill").unwrap();
    let mut fdrv = PhoneDriver::new(&fill_adb, dev, fstore);
    let submit_enabled_h = submit_enabled.clone();
    fdrv.hierarchy_override = Some(Box::new(move |_| {
        let en = if *submit_enabled_h.borrow() {
            "true"
        } else {
            "false"
        };
        Ok(format!(
            "<hierarchy rotation='0'>\
            <node class='android.widget.EditText' resource-id='com.demo:id/user_field' hint='Username' clickable='true' focusable='true' enabled='true' bounds='[20,200][700,280]'/>\
            <node class='android.widget.EditText' resource-id='com.demo:id/pass_field' hint='Password' clickable='true' focusable='true' enabled='true' bounds='[20,300][700,380]'/>\
            <node class='android.widget.Button' text='Sign In' clickable='true' enabled='{en}' bounds='[20,420][700,500]'/>\
            </hierarchy>"
        ))
    }));

    // Preflight failure on missing second field mutates ZERO fields (no tap or ADB_INPUT_B64)!
    assert_eq!(
        fdrv.fill_form(
            &[
                ("Username".into(), "alice".into()),
                ("NonExistent".into(), "x".into()),
            ],
            Some("Sign In"),
            false,
            false,
        )
        .unwrap_err()
        .code,
        "field_not_found"
    );
    assert!(!fill_adb.calls.borrow().iter().any(|c| {
        c.join(" ").contains("ADB_KEYBOARD_INPUT_TEXT") || c.join(" ").contains("input tap")
    }));

    // Preflight failure on missing submit button mutates ZERO fields
    assert_eq!(
        fdrv.fill_form(
            &[("Username".into(), "alice".into())],
            Some("Missing Button"),
            false,
            false,
        )
        .unwrap_err()
        .code,
        "submit_not_found"
    );
    assert!(
        !fill_adb
            .calls
            .borrow()
            .iter()
            .any(|c| c.join(" ").contains("ADB_KEYBOARD_INPUT_TEXT"))
    );

    // Happy path: fills both fields and taps Sign In (which transitions disabled -> enabled)
    let filled = fdrv
        .fill_form(
            &[
                ("Username".into(), "alice".into()),
                ("pass_field".into(), "s3cr3t".into()),
            ],
            Some("Sign In"),
            false,
            false,
        )
        .unwrap();
    assert_eq!(filled["filled_count"], 2);
    assert_eq!(filled["submitted"]["matched_label"], "Sign In");
    assert_eq!(filled["submitted"]["x"], 360);
    assert_eq!(filled["submitted"]["y"], 460);

    // Submit identity guard (High #4): if preflighted "Send" stays disabled while "Send later" is
    // enabled, `fill` MUST NOT tap "Send later" — fails closed with `submit_not_enabled` and
    // reports completed field names WITHOUT echoing values!
    let mut id_drv = PhoneDriver::new(
        &fill_adb,
        ResolvedDevice {
            serial: fill_adb.serial.clone(),
            device_key: "hw_fill_id".into(),
            hardware_serial: "HWFID".into(),
            hardware_id_available: true,
            endpoint: fill_adb.endpoint.clone(),
        },
        DeviceStateStore::new(tmp.path().join("fidstate"), "hw_fill_id").unwrap(),
    );
    id_drv.hierarchy_override = Some(Box::new(|_| {
        Ok("<hierarchy rotation='0'>\
            <node class='android.widget.EditText' resource-id='com.demo:id/msg_input' hint='Message' clickable='true' focusable='true' enabled='true' bounds='[20,200][700,280]'/>\
            <node class='android.widget.Button' resource-id='com.demo:id/btn_send' text='Send' clickable='true' enabled='false' bounds='[20,320][300,400]'/>\
            <node class='android.widget.Button' resource-id='com.demo:id/btn_send_later' text='Send later' clickable='true' enabled='true' bounds='[320,320][700,400]'/>\
            </hierarchy>".into())
    }));
    let sub_err = id_drv
        .fill_form(
            &[("Message".into(), "CONFIDENTIAL_BODY".into())],
            Some("Send"),
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(sub_err.code, "submit_not_enabled");
    assert_eq!(
        sub_err.data.as_ref().unwrap()["filled_fields"],
        json!(["Message"])
    );
    assert!(
        !sub_err
            .data
            .as_ref()
            .unwrap()
            .to_string()
            .contains("CONFIDENTIAL_BODY")
    );

    // 4. Fleet guard blocks `digest --follow` and `digest --out` (out requires follow)
    let phones = vec!["SER_A".to_string(), "SER_B".to_string()];
    assert_eq!(
        run_fleet_exec(&phones, &["digest".into(), "--follow".into()], None, 5.0)
            .unwrap_err()
            .code,
        "unsupported_fleet_command"
    );
    assert_eq!(
        run_fleet_exec(
            &phones,
            &["digest".into(), "--out".into(), "shared.jsonl".into()],
            None,
            5.0
        )
        .unwrap_err()
        .code,
        "out_requires_follow"
    );

    // 5. MCP exposes phontrol_digest & phontrol_fill (22 tools total) with strict upfront validation
    let mut sess = McpSession::default();
    let _ = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        None,
        None,
        5.0,
    );
    let tools = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        None,
        None,
        5.0,
    )
    .unwrap();
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tool_names.len(), 27);
    assert!(tool_names.contains(&"phontrol_devices"));
    assert!(tool_names.contains(&"phontrol_shade"));
    assert!(tool_names.contains(&"phontrol_digest"));
    assert!(tool_names.contains(&"phontrol_fill"));
    assert!(tool_names.contains(&"phontrol_find_text"));
    assert!(tool_names.contains(&"phontrol_scroll_to"));
    assert!(tool_names.contains(&"phontrol_assert"));

    let empty_fill = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "phontrol_fill", "arguments": {"fields": {}}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(empty_fill["error"]["code"], -32602);

    let bad_cur_mcp = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "phontrol_digest", "arguments": {"cursor": "../evil"}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(bad_cur_mcp["error"]["code"], -32602);

    let reset_peek_mcp = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "phontrol_digest", "arguments": {"reset": true, "peek": true}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(reset_peek_mcp["error"]["code"], -32602);

    let blank_submit_mcp = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "phontrol_fill", "arguments": {"fields": {"A": "1"}, "submit": "   "}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(blank_submit_mcp["error"]["code"], -32602);
}

#[test]
fn test_v080_scroll_to_find_text_assert_and_wait_upgrades() {
    use phontrol::batch::{execute_batch, parse_batch_document};
    use phontrol::mcp::{McpSession, handle_mcp_request};
    use std::cell::Cell;
    use std::rc::Rc;

    let tmp = tempfile::tempdir().unwrap();

    // 1. `find_text`: zero-mutation query returning live [epoch.n] refs + exact/substring/0-match
    let adb = MockAdb::new();
    let dev = ResolvedDevice {
        serial: adb.serial.clone(),
        device_key: "hw_v080".into(),
        hardware_serial: "HW80".into(),
        hardware_id_available: true,
        endpoint: adb.endpoint.clone(),
    };
    let store = DeviceStateStore::new(tmp.path().join("s080"), &dev.device_key).unwrap();
    let mut drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
    drv.hierarchy_override = Some(Box::new(|_| {
        Ok("<hierarchy rotation='0'>\
            <node class='android.widget.TextView' text='Followers: 1,234' bounds='[20,80][400,140]'/>\
            <node class='android.widget.Button' text='Follow' clickable='true' enabled='true' bounds='[500,80][700,140]'/>\
            <node class='android.widget.Button' text='Disabled Action' clickable='true' enabled='false' bounds='[20,200][300,260]'/>\
            </hierarchy>".into())
    }));

    let ft_sub = drv.find_text("follow", false, "off").unwrap();
    assert_eq!(ft_sub["count"], 2);
    assert!(ft_sub["matches"][0]["ref"].as_str().unwrap().contains('.'));
    let ft_exact = drv.find_text("Follow", true, "off").unwrap();
    assert_eq!(ft_exact["count"], 1);
    assert_eq!(ft_exact["matches"][0]["x"], 600);
    let ft_none = drv.find_text("NonExistentXYZ", false, "off").unwrap();
    assert_eq!(ft_none["count"], 0);

    // 2. `scroll_to`: 0 scrolls if already present; N scrolls + --tap; end_of_list early stop; disabled guard
    let st0 = drv
        .scroll_to("Follow", "down", 5, 0.6, true, false, false)
        .unwrap();
    assert_eq!(st0["found"], true);
    assert_eq!(st0["scrolls"], 0);
    assert_eq!(st0["tapped"], false);

    // Disabled element fails closed on --tap
    assert_eq!(
        drv.scroll_to("Disabled Action", "down", 2, 0.6, true, false, true)
            .unwrap_err()
            .code,
        "element_disabled"
    );

    // Multi-scroll find + tap: target appears after 2 swipes
    let swipe_count = Rc::new(Cell::new(0usize));
    let swipe_count_hook = swipe_count.clone();
    let scroll_adb = MockAdb::new().with_hook(move |args| {
        if args.join(" ").contains("input swipe") {
            swipe_count_hook.set(swipe_count_hook.get() + 1);
        }
        None
    });
    let mut sdrv = PhoneDriver::new(
        &scroll_adb,
        dev.clone(),
        DeviceStateStore::new(tmp.path().join("s080_scroll"), "hw_v080_s").unwrap(),
    );
    let swipe_count_h = swipe_count.clone();
    sdrv.hierarchy_override = Some(Box::new(move |_| {
        let n = swipe_count_h.get();
        if n == 0 {
            Ok("<hierarchy rotation='0'><node class='android.widget.TextView' text='Row 1' bounds='[20,100][600,180]'/></hierarchy>".into())
        } else if n == 1 {
            Ok("<hierarchy rotation='0'><node class='android.widget.TextView' text='Row 2' bounds='[20,100][600,180]'/></hierarchy>".into())
        } else {
            Ok("<hierarchy rotation='0'><node class='android.widget.Button' text='Save Changes' clickable='true' enabled='true' bounds='[100,600][500,700]'/></hierarchy>".into())
        }
    }));

    let st_found = sdrv
        .scroll_to("Save Changes", "down", 6, 0.6, true, false, true)
        .unwrap();
    assert_eq!(st_found["found"], true);
    assert_eq!(st_found["scrolls"], 2);
    assert_eq!(st_found["tapped"], true);
    assert_eq!(st_found["x"], 300);
    assert_eq!(st_found["y"], 650);

    // End-of-list early stop: stops after 1 swipe when screen stops changing (instead of 10 swipes!)
    let eol_swipes = Rc::new(Cell::new(0usize));
    let eol_hook = eol_swipes.clone();
    let eol_adb = MockAdb::new().with_hook(move |args| {
        if args.join(" ").contains("input swipe") {
            eol_hook.set(eol_hook.get() + 1);
        }
        None
    });
    let mut eol_drv = PhoneDriver::new(
        &eol_adb,
        dev.clone(),
        DeviceStateStore::new(tmp.path().join("s080_eol"), "hw_v080_eol").unwrap(),
    );
    eol_drv.hierarchy_override = Some(Box::new(|_| {
        Ok("<hierarchy rotation='0'><node class='android.widget.TextView' text='Bottom Row' bounds='[20,100][600,180]'/></hierarchy>".into())
    }));
    let eol_err = eol_drv
        .scroll_to("Never Appears", "down", 10, 0.6, false, false, false)
        .unwrap_err();
    assert_eq!(eol_err.code, "not_found");
    assert_eq!(eol_err.data.as_ref().unwrap()["stop_reason"], "end_of_list");
    assert_eq!(eol_swipes.get(), 1);

    // 3. `assert_state`: multi-predicate pass, failure details, empty-tree --gone fail-closed, conflict
    assert_eq!(
        drv.assert_state(
            &[],
            &[],
            Some("com.example.app"),
            Some("com.example.app"),
            false,
            false,
        )
        .unwrap_err()
        .code,
        "conflicting_predicates"
    );
    let a_ok = drv
        .assert_state(
            &["Followers".into()],
            &["Error Toast".into()],
            Some("com.example.app"),
            Some("com.other.app"),
            true,
            false,
        )
        .unwrap();
    assert_eq!(a_ok["passed"], true);

    let a_fail = drv
        .assert_state(
            &["Missing Banner".into()],
            &["Follow".into()],
            Some("com.wrong.pkg"),
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(a_fail["passed"], false);
    assert_eq!(a_fail["failed_checks"].as_array().unwrap().len(), 3);

    // Empty UI tree MUST fail closed on --gone
    let mut empty_drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
    empty_drv.hierarchy_override = Some(Box::new(|_| Ok("<hierarchy rotation='0'/>".into())));
    let a_empty = empty_drv
        .assert_state(&[], &["Error".into()], None, None, false, false)
        .unwrap();
    assert_eq!(a_empty["passed"], false);

    // 4. `wait_for_extended`: --any-text returns matched_text; --not-pkg waits for app transition
    let w_any = drv
        .wait_for_extended(
            None,
            &["Rate Limited".into(), "Followers".into()],
            None,
            None,
            Some("com.splash.app"),
            false,
            false,
            false,
            None,
            false,
            false,
            1,
            1.5,
            0.05,
            2.0,
        )
        .unwrap();
    assert_eq!(w_any["matched"], true);
    assert_eq!(w_any["matched_text"], "Followers");

    // 5. Batch execution supports `scroll_to`, `wait` (`any_text`/`not_pkg`), and `assert`
    let batch_json = r#"[
        {"action": "wait", "any_text": ["Nope", "Follow"], "not_pkg": "com.splash.app", "timeout": 2.0, "interval": 0.05},
        {"action": "scroll_to", "query": "Follow", "exact": true, "max_scrolls": 2},
        {"action": "assert", "text": ["Followers"], "gone": ["Crash"], "pkg": "com.example.app", "unlocked": true}
    ]"#;
    let steps = parse_batch_document(batch_json).unwrap();
    let (rep, code) = execute_batch(&drv, &steps, false);
    assert_eq!(code, 0);
    assert_eq!(rep["executed"], 3);
    assert_eq!(rep["failed"], 0);

    // Failing assert in batch returns non-zero AND preserves structured failure `data` (Medium #7)
    let bad_assert_steps =
        parse_batch_document(r#"[{"action": "assert", "text": "DoesNotExist"}]"#).unwrap();
    let (bad_rep, bad_code) = execute_batch(&drv, &bad_assert_steps, false);
    assert_ne!(bad_code, 0);
    assert_eq!(bad_rep["steps"][0]["data"]["passed"], false);

    // Batch preflight rejects whitespace-only scroll_to.query BEFORE running earlier steps (Medium #4)
    assert_eq!(
        parse_batch_document(
            r#"[{"action": "key", "key": "home"}, {"action": "scroll_to", "query": "   "}]"#
        )
        .unwrap_err()
        .code,
        "invalid_batch_step"
    );

    // High #3: Long >160-char label ending in "forbidden" + hint-only input caught by assert --gone & find_text!
    let long_prefix = "x".repeat(180);
    let long_xml = format!(
        "<hierarchy rotation='0'>\
         <node class='android.widget.TextView' text='{long_prefix} forbidden' bounds='[20,80][700,160]'/>\
         <node class='android.widget.EditText' text='' hint='Search posts' clickable='true' enabled='true' bounds='[20,180][700,260]'/>\
         </hierarchy>"
    );
    let fresh_store =
        DeviceStateStore::new(tmp.path().join("s080_fresh_refs"), "hw_v080_fresh").unwrap();
    let mut long_drv = PhoneDriver::new(&adb, dev.clone(), fresh_store.clone());
    long_drv.hierarchy_override = Some(Box::new(move |_| Ok(long_xml.clone())));

    // Medium #3: find_text miss MUST NOT create/mutate refs.json!
    let ft_miss = long_drv.find_text("TotallyAbsent", false, "off").unwrap();
    assert_eq!(ft_miss["count"], 0);
    assert!(fresh_store.peek_refs_readonly().is_none());

    // Long >160-char tail is matched by find_text AND fails assert --gone!
    let ft_long = long_drv.find_text("forbidden", false, "off").unwrap();
    assert_eq!(ft_long["count"], 1);
    let gone_long = long_drv
        .assert_state(&[], &["forbidden".into()], None, None, false, false)
        .unwrap();
    assert_eq!(gone_long["passed"], false);

    // Hint-only input matched by assert --text and fails assert --gone!
    let hint_ok = long_drv
        .assert_state(&["Search posts".into()], &[], None, None, false, false)
        .unwrap();
    assert_eq!(hint_ok["passed"], true);
    let hint_gone = long_drv
        .assert_state(&[], &["Search posts".into()], None, None, false, false)
        .unwrap();
    assert_eq!(hint_gone["passed"], false);

    // Low #1: find_text_limited truncates cleanly with total_matches & truncated flag
    let ft_lim = drv.find_text_limited("follow", false, "off", 1).unwrap();
    assert_eq!(ft_lim["total_matches"], 2);
    assert_eq!(ft_lim["count"], 1);
    assert_eq!(ft_lim["truncated"], true);

    // High #4: unknown lock state (dumpsys window missing keyguard markers) MUST fail assert --unlocked!
    let no_kg_adb = MockAdb::new().with_hook(|args| {
        if args.join(" ").contains("dumpsys window") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "mCurrentFocus=Window{123 u0 com.example.app/.MainActivity}\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });
    let no_kg_drv = PhoneDriver::new(&no_kg_adb, dev.clone(), store.clone());
    let unk_lock = no_kg_drv
        .assert_state(&[], &[], None, None, true, false)
        .unwrap();
    assert_eq!(unk_lock["passed"], false);
    assert_eq!(unk_lock["lock_known"], false);

    // 6. MCP upfront validation rejects empty predicates, change+stable_frame conflict, and blank scalar assert text
    let mut sess = McpSession::default();
    let _ = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        None,
        None,
        5.0,
    );
    let empty_assert = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "phontrol_assert", "arguments": {}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(empty_assert["error"]["code"], -32602);
    let conflict_wait = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "phontrol_wait", "arguments": {"pkg": "com.a.b", "not_pkg": "com.a.b"}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(conflict_wait["error"]["code"], -32602);
    let conflict_frame_wait = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "phontrol_wait", "arguments": {"change": true, "stable_frame": true}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(conflict_frame_wait["error"]["code"], -32602);
    let blank_scalar_assert = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "phontrol_assert", "arguments": {"text": "   "}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(blank_scalar_assert["error"]["code"], -32602);
}

#[test]
fn test_v090_devices_details_and_aliases() {
    use phontrol::devices::{
        alias_list, alias_remove, alias_set, list_devices_report, resolve_device_with_aliases,
    };
    use phontrol::fleet::{resolve_fleet_serials_with_aliases, run_fleet_exec};
    use phontrol::mcp::{McpSession, handle_mcp_request};
    use phontrol::state::{aliases_path, validate_alias_name};
    use std::cell::RefCell;
    use std::rc::Rc;

    // 1. Alias name validation
    assert!(validate_alias_name("tiktok-1").is_ok());
    assert!(validate_alias_name("qa_phone").is_ok());
    assert_eq!(validate_alias_name("").unwrap_err().code, "invalid_alias");
    assert_eq!(
        validate_alias_name("1phone").unwrap_err().code,
        "invalid_alias"
    );
    assert_eq!(
        validate_alias_name("../evil").unwrap_err().code,
        "invalid_alias"
    );
    assert_eq!(
        validate_alias_name("emulator-5554").unwrap_err().code,
        "invalid_alias"
    );

    let tmp = tempfile::tempdir().unwrap();
    let sdir = tmp.path().join("state090");

    // Dynamic mock device table so we can test USB -> Tailscale Wi-Fi transport switching!
    let devices_out = Rc::new(RefCell::new(
        "List of devices attached\nUSB_SER_1           device product:p model:Pixel_8 device:d transport_id:1\n".to_string(),
    ));
    let devices_out_c = devices_out.clone();
    let adb = MockAdb::new().with_hook(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: devices_out_c.borrow().clone(),
                stderr: String::new(),
            }));
        }
        let joined = args.join(" ");
        if joined.contains("getprop ro.serialno") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "HW_PHONE_ALPHA\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("getprop ro.build.version.release") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "14\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("getprop ro.build.version.sdk") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "34\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("getprop ro.product.manufacturer") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Google\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("getprop ro.product.model") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Pixel 8\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("ip -o -4 addr show") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "1: lo inet 127.0.0.1/8 scope host lo\n2: wlan0 inet 192.168.1.44/24 scope global wlan0\n3: tailscale0 inet 100.88.12.5/32 scope global tailscale0\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });

    // 2. alias_set rejects offline serial by default & rejects serial name collision
    assert_eq!(
        alias_set(&adb, &sdir, "qa1", "MISSING_SER", false, 5.0)
            .unwrap_err()
            .code,
        "device_unavailable"
    );
    assert_eq!(
        alias_set(&adb, &sdir, "USB_SER_1", "USB_SER_1", false, 5.0)
            .unwrap_err()
            .code,
        "alias_conflicts_with_serial"
    );

    // Online alias_set captures hardware_serial + device_key and writes 0600 aliases.json
    let saved = alias_set(&adb, &sdir, "tiktok-1", "USB_SER_1", false, 5.0).unwrap();
    assert_eq!(saved["alias"], "tiktok-1");
    assert_eq!(saved["hardware_serial"], "HW_PHONE_ALPHA");
    assert_eq!(saved["online"], true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(aliases_path(&sdir))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 3. Direct alias resolution & devices --details enrichment
    let r1 = resolve_device_with_aliases(&adb, Some("tiktok-1"), &sdir, 5.0).unwrap();
    assert_eq!(r1.serial, "USB_SER_1");

    let basic = list_devices_report(&adb, &sdir, false, 5.0).unwrap();
    assert_eq!(basic["count"], 1);
    assert_eq!(basic["devices"][0]["transport"], "usb");
    assert_eq!(basic["devices"][0]["aliases"], json!(["tiktok-1"]));

    let detailed = list_devices_report(&adb, &sdir, true, 5.0).unwrap();
    let d0 = &detailed["devices"][0];
    assert_eq!(d0["hardware_serial"], "HW_PHONE_ALPHA");
    assert_eq!(d0["android_version"], "14");
    assert_eq!(d0["sdk_int"], 34);
    assert_eq!(d0["manufacturer"], "Google");
    assert_eq!(d0["model"], "Pixel 8");
    assert_eq!(d0["wifi_ip"], "192.168.1.44");
    assert_eq!(d0["tailscale_ip"], "100.88.12.5");
    assert_eq!(d0["battery_pct"], 82);
    assert_eq!(d0["locked"], false);
    assert_eq!(d0["lock_known"], true);
    assert_eq!(d0["aliases"], json!(["tiktok-1"]));

    // 4. Switch phone from USB -> Tailscale TCP: alias auto-resolves via hardware_serial!
    *devices_out.borrow_mut() =
        "List of devices attached\n100.88.12.5:5555           device product:p model:Pixel_8 device:d transport_id:2\n".to_string();
    let r_tcp = resolve_device_with_aliases(&adb, Some("tiktok-1"), &sdir, 5.0).unwrap();
    assert_eq!(r_tcp.serial, "100.88.12.5:5555");

    let al = alias_list(&adb, &sdir).unwrap();
    assert_eq!(al["count"], 1);
    assert_eq!(al["aliases"][0]["online"], true);
    assert_eq!(al["aliases"][0]["resolved_serial"], "100.88.12.5:5555");

    let det_tcp = list_devices_report(&adb, &sdir, true, 5.0).unwrap();
    assert_eq!(det_tcp["devices"][0]["transport"], "tcp");
    assert_eq!(det_tcp["devices"][0]["aliases"], json!(["tiktok-1"]));

    // 5. Fleet resolves aliases & blocks `alias` inside `fleet exec`
    let ftargets = resolve_fleet_serials_with_aliases(&adb, Some("tiktok-1"), Some(&sdir)).unwrap();
    assert_eq!(ftargets, vec!["100.88.12.5:5555".to_string()]);
    assert_eq!(
        run_fleet_exec(&ftargets, &["alias".into(), "list".into()], None, 5.0)
            .unwrap_err()
            .code,
        "unsupported_fleet_command"
    );

    // 6. alias_remove & missing error & corrupt aliases.json fail-closed
    let rm = alias_remove(&sdir, "tiktok-1", 5.0).unwrap();
    assert_eq!(rm["removed"], true);
    assert_eq!(
        alias_remove(&sdir, "tiktok-1", 5.0).unwrap_err().code,
        "alias_not_found"
    );
    std::fs::write(aliases_path(&sdir), "{not valid json").unwrap();
    assert_eq!(
        resolve_device_with_aliases(&adb, Some("tiktok-1"), &sdir, 5.0)
            .unwrap_err()
            .code,
        "corrupt_aliases"
    );

    // 7. MCP phontrol_devices validates `details` boolean strictly before touching ADB
    let mut sess = McpSession::default();
    let _ = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        None,
        None,
        5.0,
    );
    let bad_devs = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "phontrol_devices", "arguments": {"details": "yes"}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(bad_devs["error"]["code"], -32602);
}

#[test]
fn test_v090_codex_security_and_edge_regressions() {
    use phontrol::devices::{
        alias_list, alias_set, list_devices_report, resolve_device_with_aliases,
        resolve_device_with_aliases_mode,
    };
    use phontrol::errors::PhontrolError;
    use phontrol::state::{DeviceStateStore, aliases_path, lock_aliases};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    let tmp = tempfile::tempdir().unwrap();
    let sdir = tmp.path().join("state_codex_090");

    // Dynamic inventory + per-serial hardware_serial map + optional ADB failure switch.
    let devices_out = Rc::new(RefCell::new(
        "List of devices attached\n100.88.12.5:5555\tdevice product:p model:Pixel_8 device:d transport_id:1\n".to_string(),
    ));
    let hw_map = Rc::new(RefCell::new(HashMap::<String, (String, String)>::from([(
        "100.88.12.5:5555".to_string(),
        ("default".to_string(), "HW_BOOT_ALPHA".to_string()),
    )])));
    let fail_adb = Rc::new(RefCell::new(false));
    let ip_out = Rc::new(RefCell::new(
        "1: lo inet 127.0.0.1/8 scope host lo\n2: eth0 inet 10.0.0.9/24 scope global eth0\n3: wlan0 inet 192.168.50.11/24 scope global wlan0\n4: tailscale0 inet 100.88.12.5/32 scope global tailscale0\n".to_string(),
    ));

    let devices_out_c = devices_out.clone();
    let hw_map_c = hw_map.clone();
    let fail_adb_c = fail_adb.clone();
    let ip_out_c = ip_out.clone();

    let adb = MockAdb::new().with_serial_hook(move |serial, args| {
        if *fail_adb_c.borrow() {
            return Some(Err(PhontrolError::device(
                "adb_error",
                "mock adb server offline",
            )));
        }
        if args.first().map(String::as_str) == Some("devices") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: devices_out_c.borrow().clone(),
                stderr: String::new(),
            }));
        }
        let target_serial = serial.unwrap_or_default().to_string();
        let joined = args.join(" ");
        if joined.contains("getprop ro.serialno") {
            let val = hw_map_c
                .borrow()
                .get(&target_serial)
                .map(|(p, _)| p.clone())
                .unwrap_or_default();
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: format!("{val}\n"),
                stderr: String::new(),
            }));
        }
        if joined.contains("getprop ro.boot.serialno") {
            let val = hw_map_c
                .borrow()
                .get(&target_serial)
                .map(|(_, b)| b.clone())
                .unwrap_or_default();
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: format!("{val}\n"),
                stderr: String::new(),
            }));
        }
        if joined.contains("ip -o -4 addr show") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: ip_out_c.borrow().clone(),
                stderr: String::new(),
            }));
        }
        None
    });

    // Medium #1: ro.serialno="default" falls back to ro.boot.serialno consistently everywhere.
    let saved = alias_set(&adb, &sdir, "alpha", "100.88.12.5:5555", false, 5.0).unwrap();
    assert_eq!(saved["hardware_serial"], "HW_BOOT_ALPHA");
    let resolved = resolve_device_with_aliases(&adb, Some("alpha"), &sdir, 5.0).unwrap();
    assert_eq!(resolved.hardware_serial, "HW_BOOT_ALPHA");
    let det = list_devices_report(&adb, &sdir, true, 5.0).unwrap();
    assert_eq!(det["devices"][0]["hardware_serial"], "HW_BOOT_ALPHA");
    assert_eq!(det["devices"][0]["wifi_ip"], "192.168.50.11"); // eth0 ignored, wlan0 picked

    // High #1: Reused TCP IP:port now occupied by a DIFFERENT phone MUST NOT match alias `alpha`!
    hw_map.borrow_mut().insert(
        "100.88.12.5:5555".to_string(),
        ("HW_PHONE_BETA".to_string(), String::new()),
    );
    assert_eq!(
        resolve_device_with_aliases(&adb, Some("alpha"), &sdir, 5.0)
            .unwrap_err()
            .code,
        "device_unavailable"
    );
    let al_reused = alias_list(&adb, &sdir).unwrap();
    assert_eq!(al_reused["aliases"][0]["status"], "offline");
    assert_eq!(al_reused["aliases"][0]["online"], false);
    let det_reused = list_devices_report(&adb, &sdir, true, 5.0).unwrap();
    assert_eq!(det_reused["devices"][0]["aliases"], json!([]));

    // High #2: Duplicate hardware_serial across two online transports MUST fail closed (`alias_ambiguous`).
    *devices_out.borrow_mut() = concat!(
        "List of devices attached\n",
        "USB_ALPHA\tdevice product:p model:Pixel_8 device:d transport_id:1\n",
        "100.88.12.5:5555\tdevice product:p model:Pixel_8 device:d transport_id:2\n",
    )
    .to_string();
    hw_map.borrow_mut().insert(
        "USB_ALPHA".to_string(),
        ("HW_BOOT_ALPHA".to_string(), String::new()),
    );
    hw_map.borrow_mut().insert(
        "100.88.12.5:5555".to_string(),
        ("HW_BOOT_ALPHA".to_string(), String::new()),
    );
    assert_eq!(
        resolve_device_with_aliases(&adb, Some("alpha"), &sdir, 5.0)
            .unwrap_err()
            .code,
        "alias_ambiguous"
    );
    let al_amb = alias_list(&adb, &sdir).unwrap();
    assert_eq!(al_amb["aliases"][0]["status"], "ambiguous");
    assert_eq!(al_amb["aliases"][0]["online"], false);
    assert!(al_amb["aliases"][0]["resolved_serial"].is_null());
    assert_eq!(
        al_amb["aliases"][0]["candidates"],
        json!(["100.88.12.5:5555", "USB_ALPHA"])
    );
    let det_amb = list_devices_report(&adb, &sdir, true, 5.0).unwrap();
    assert_eq!(det_amb["devices"][0]["aliases"], json!([]));
    assert_eq!(det_amb["devices"][1]["aliases"], json!([]));

    // High #3: exact_serial_only rejects disconnected concrete serial without falling through to alias;
    // attached offline serial colliding with an alias fails with device_unavailable instead of jumping!
    *devices_out.borrow_mut() = concat!(
        "List of devices attached\n",
        "alpha\toffline product:p model:Pixel_8 device:d transport_id:3\n",
        "USB_ALPHA\tdevice product:p model:Pixel_8 device:d transport_id:1\n",
    )
    .to_string();
    assert_eq!(
        resolve_device_with_aliases(&adb, Some("alpha"), &sdir, 5.0)
            .unwrap_err()
            .code,
        "device_unavailable"
    );
    *devices_out.borrow_mut() =
        "List of devices attached\nUSB_ALPHA\tdevice product:p model:Pixel_8 device:d transport_id:1\n"
            .to_string();
    assert_eq!(
        resolve_device_with_aliases_mode(&adb, Some("alpha"), &sdir, 5.0, true)
            .unwrap_err()
            .code,
        "device_unavailable"
    );

    // Medium #5: blank serial_flag ("   ") falls back to default selection (single online device).
    let blank_res = resolve_device_with_aliases(&adb, Some("   "), &sdir, 5.0).unwrap();
    assert_eq!(blank_res.serial, "USB_ALPHA");

    // Medium #6: alias_list reports status="unknown" + adb_available=false on ADB failure,
    // and alias_set --allow-offline on the same serial preserves existing hardware_serial.
    *fail_adb.borrow_mut() = true;
    let al_unk = alias_list(&adb, &sdir).unwrap();
    assert_eq!(al_unk["adb_available"], false);
    assert_eq!(al_unk["aliases"][0]["status"], "unknown");
    assert!(al_unk["aliases"][0]["online"].is_null());
    *fail_adb.borrow_mut() = false;

    *devices_out.borrow_mut() = "List of devices attached\n".to_string();
    let kept = alias_set(&adb, &sdir, "alpha", "100.88.12.5:5555", true, 5.0).unwrap();
    assert_eq!(kept["online"], false);
    assert_eq!(kept["hardware_serial"], "HW_BOOT_ALPHA");

    // Low #1: emulator-5554 classified as "emulator", and wifi_ip is null when only eth0 exists.
    *devices_out.borrow_mut() =
        "List of devices attached\nemulator-5554\tdevice product:sdk model:Emulator device:emu transport_id:9\n"
            .to_string();
    *ip_out.borrow_mut() = "1: lo inet 127.0.0.1/8\n2: eth0 inet 10.0.2.15/24\n".to_string();
    let emu_det = list_devices_report(&adb, &sdir, true, 5.0).unwrap();
    assert_eq!(emu_det["devices"][0]["transport"], "emulator");
    assert!(emu_det["devices"][0]["wifi_ip"].is_null());

    // Medium #7: non-finite / out-of-range lock_timeout rejected cleanly in both lock_aliases and DeviceStateStore::lock.
    assert_eq!(
        lock_aliases(&sdir, f64::INFINITY).unwrap_err().code,
        "invalid_lock_timeout"
    );
    assert_eq!(
        lock_aliases(&sdir, f64::NAN).unwrap_err().code,
        "invalid_lock_timeout"
    );
    let store = DeviceStateStore::new(sdir.clone(), "tr_0123456789abcdef").unwrap();
    assert_eq!(
        store.lock(f64::INFINITY).unwrap_err().code,
        "invalid_lock_timeout"
    );
    assert_eq!(store.lock(0.0).unwrap_err().code, "invalid_lock_timeout");

    // Medium #2 & #3: duplicate JSON keys rejected with corrupt_aliases; loose Unix perms rejected with unsafe_alias_permissions.
    let apath = aliases_path(&sdir);
    std::fs::write(&apath, r#"{"dup":{"serial":"S1"},"dup":{"serial":"S2"}}"#).unwrap();
    assert_eq!(
        resolve_device_with_aliases(&adb, Some("dup"), &sdir, 5.0)
            .unwrap_err()
            .code,
        "corrupt_aliases"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&apath, r#"{"okname":{"serial":"S1"}}"#).unwrap();
        std::fs::set_permissions(&apath, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            resolve_device_with_aliases(&adb, Some("okname"), &sdir, 5.0)
                .unwrap_err()
                .code,
            "unsafe_alias_permissions"
        );
    }

    // u2.apk release URL regression (upstream publishes u2.apk on GitHub Releases, not raw git tree)
    assert_eq!(
        phontrol::u2::U2_APK_URL,
        format!(
            "https://github.com/openatx/uiautomator2/releases/download/u2-{}/u2.apk",
            phontrol::u2::U2_APK_VERSION
        )
    );
    assert_eq!(phontrol::u2::U2_APK_SHA256.len(), 64);
    let fake_apk = tmp.path().join("custom.apk");
    std::fs::write(&fake_apk, b"PK\x03\x04").unwrap();
    assert_eq!(
        phontrol::u2::resolve_or_fetch_u2_apk(Some(&fake_apk)).unwrap(),
        fake_apk
    );
    assert_eq!(
        phontrol::u2::resolve_or_fetch_u2_apk(Some(&tmp.path().join("missing.apk")))
            .unwrap_err()
            .code,
        "file_not_found"
    );
}

#[test]
fn test_v092_sms_list_include_mms_and_rcs_merge() {
    use phontrol::comms::sms_list_with_options;
    use phontrol::mcp::{McpSession, handle_mcp_request};
    use std::cell::RefCell;
    use std::rc::Rc;

    let fail_bulk_addr = Rc::new(RefCell::new(false));
    let fail_bulk_addr_c = fail_bulk_addr.clone();

    let adb = MockAdb::new().with_hook(move |args| {
        let joined = args.join(" ");
        if joined.contains("am get-current-user") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "0\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://sms/inbox") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Row: 0 _id=10, address=+15550001111, date=1700000100000, type=1, read=1, body=Legacy SMS hello\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://mms/inbox") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: concat!(
                    "Row: 0 _id=1, date=1700000200, msg_box=1, read=0, ct_t=text/plain, sub=NULL\n",
                    "Row: 1 _id=2, date=1700000050, msg_box=1, read=1, ct_t=application/vnd.wap.multipart.related, sub=Photo caption\n",
                )
                .into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://mms/part") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Row: 0 mid=1, ct=text/plain, text=RCS message with, comma=ok\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://mms/addr") {
            if *fail_bulk_addr_c.borrow() {
                return Some(Ok(CmdOutput {
                    returncode: 0,
                    stdout: "Error while accessing provider:mms\njava.lang.IllegalArgumentException: Unknown URI\n".into(),
                    stderr: String::new(),
                }));
            }
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: concat!(
                    "Row: 0 msg_id=1, type=130, address=insert-address-token\n",
                    "Row: 1 msg_id=1, type=137, address=+15559998888\n",
                    "Row: 2 msg_id=1, type=151, address=+15550009999\n",
                    "Row: 3 msg_id=2, type=137, address=+15557776666\n",
                )
                .into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://mms/1/addr") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Row: 0 type=137, address=+15559998888\n".into(),
                stderr: String::new(),
            }));
        }
        if joined.contains("content://mms/2/addr") {
            return Some(Ok(CmdOutput {
                returncode: 0,
                stdout: "Row: 0 type=137, address=+15557776666\n".into(),
                stderr: String::new(),
            }));
        }
        None
    });

    // Default (include_mms=false) returns SMS only
    let sms_only = sms_list_with_options(&adb, "SER1", "inbox", 20, None, false).unwrap();
    assert_eq!(sms_only["include_mms"], false);
    assert_eq!(sms_only["count"], 1);
    assert_eq!(sms_only["messages"][0]["protocol"], "sms");

    // include_mms=true merges SMS + RCS + MMS sorted by date_ms DESC (with seconds -> ms conversion)
    let merged = sms_list_with_options(&adb, "SER1", "inbox", 20, None, true).unwrap();
    assert_eq!(merged["include_mms"], true);
    assert_eq!(merged["count"], 3);
    assert_eq!(merged["messages"][0]["protocol"], "rcs");
    assert_eq!(merged["messages"][0]["id"], 1);
    assert_eq!(merged["messages"][0]["address"], "+15559998888");
    assert_eq!(merged["messages"][0]["date_ms"], 1700000200000i64);
    assert_eq!(merged["messages"][0]["body"], "RCS message with, comma=ok");
    assert_eq!(merged["messages"][1]["protocol"], "sms");
    assert_eq!(merged["messages"][1]["id"], 10);
    assert_eq!(merged["messages"][2]["protocol"], "mms");
    assert_eq!(merged["messages"][2]["body"], "Photo caption");

    // --from filter works across merged SMS/MMS/RCS
    let filtered = sms_list_with_options(&adb, "SER1", "inbox", 20, Some("9998888"), true).unwrap();
    assert_eq!(filtered["count"], 1);
    assert_eq!(filtered["messages"][0]["protocol"], "rcs");

    // Fallback to per-message content://mms/<id>/addr when bulk content://mms/addr fails
    *fail_bulk_addr.borrow_mut() = true;
    let fallback = sms_list_with_options(&adb, "SER1", "inbox", 20, None, true).unwrap();
    assert_eq!(fallback["count"], 3);
    assert_eq!(fallback["messages"][0]["address"], "+15559998888");
    assert_eq!(fallback["messages"][2]["address"], "+15557776666");

    // MCP phontrol_sms_list validates include_mms strictly
    let mut sess = McpSession::default();
    let _ = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        None,
        None,
        5.0,
    );
    let bad = handle_mcp_request(
        &mut sess,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "phontrol_sms_list", "arguments": {"include_mms": "yes"}}}),
        None,
        None,
        5.0,
    )
    .unwrap();
    assert_eq!(bad["error"]["code"], -32602);
}

#[test]
fn test_v0100_ios_backend_parsing_axp_wda_and_simctl() {
    use phontrol::ios::discovery::parse_simctl_devices_json;
    use phontrol::ios::wda::{map_xcui_role, parse_wda_source_xml};
    use phontrol::ios::{
        DevicePlatform, compute_ios_device_key, ios_backend_hint, mach_24mhz_ticks_from_nanos,
        parse_cg_rect, parse_ios_major_version, pixel_to_hid_norm,
    };

    // 1. Platform parsing, keys, version & backend selection
    assert_eq!(
        DevicePlatform::parse("android"),
        Some(DevicePlatform::Android)
    );
    assert_eq!(DevicePlatform::parse("iphone"), Some(DevicePlatform::Ios));
    assert_eq!(
        DevicePlatform::parse("ios-sim"),
        Some(DevicePlatform::IosSim)
    );
    assert_eq!(
        DevicePlatform::parse("simulator"),
        Some(DevicePlatform::IosSim)
    );
    assert_eq!(DevicePlatform::parse("blackberry"), None);

    assert!(compute_ios_device_key("00008130-ABCD", DevicePlatform::Ios).starts_with("ios_"));
    assert!(compute_ios_device_key("D998E389-SIM", DevicePlatform::IosSim).starts_with("sim_"));
    assert_eq!(parse_ios_major_version("27.0.1"), Some(27));
    assert_eq!(parse_ios_major_version("18.4"), Some(18));
    assert_eq!(
        ios_backend_hint("27.0.1", DevicePlatform::Ios),
        "coredevice"
    );
    assert_eq!(ios_backend_hint("26.5", DevicePlatform::Ios), "wda");
    assert_eq!(
        ios_backend_hint("26.5", DevicePlatform::IosSim),
        "simctl+wda"
    );

    // 2. Geometry & 24 MHz mach ticks
    assert_eq!(
        parse_cg_rect("{{12.5, 44}, {375, 812}}"),
        Some((12.5, 44.0, 375.0, 812.0))
    );
    assert_eq!(parse_cg_rect("invalid"), None);
    assert_eq!(pixel_to_hid_norm(0, 0, 1179, 2556), (0, 0));
    assert_eq!(pixel_to_hid_norm(1179, 2556, 1179, 2556), (65535, 65535));
    let (mx, my) = pixel_to_hid_norm(590, 1278, 1179, 2556);
    assert!((mx as i32 - 32768).abs() <= 40);
    assert!((my as i32 - 32768).abs() <= 40);
    // 1 second = 1_000_000_000 ns = 24_000_000 ticks at 24 MHz
    assert_eq!(mach_24mhz_ticks_from_nanos(1_000_000_000), 24_000_000);

    // 3. simctl JSON parser filters to iOS runtimes and respects booted vs shutdown
    let sim_json = r#"{
        "devices": {
            "com.apple.CoreSimulator.SimRuntime.watchOS-12-0": [
                {"udid": "WATCH-1", "name": "Apple Watch", "state": "Booted", "isAvailable": true}
            ],
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
                {"udid": "SIM-BOOTED", "name": "iPhone 17e", "state": "Booted", "isAvailable": true},
                {"udid": "SIM-SHUT", "name": "iPhone 17 Pro", "state": "Shutdown", "isAvailable": true}
            ]
        }
    }"#;
    let booted = parse_simctl_devices_json(sim_json, false);
    assert_eq!(booted.len(), 1);
    assert_eq!(booted[0].udid, "SIM-BOOTED");
    assert_eq!(booted[0].os_version, "26.5");
    assert_eq!(booted[0].platform, DevicePlatform::IosSim);
    assert_eq!(parse_simctl_devices_json(sim_json, true).len(), 2);

    // 4. WDA XML parser scales points -> 3x pixels, redacts passwords, clips scroll areas
    assert_eq!(map_xcui_role("XCUIElementTypeButton"), "button");
    assert_eq!(map_xcui_role("XCUIElementTypeSecureTextField"), "input");
    assert_eq!(map_xcui_role("XCUIElementTypeSwitch"), "switch");
    let wda_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="Settings" bundleId="com.apple.Preferences" x="0" y="0" width="393" height="852" visible="true" enabled="true">
        <XCUIElementTypeButton type="XCUIElementTypeButton" name="SignInBtn" label="Sign In" x="20" y="100" width="353" height="44" visible="true" enabled="true" accessible="true"/>
        <XCUIElementTypeSecureTextField type="XCUIElementTypeSecureTextField" name="PassField" value="supersecret123" placeholderValue="Password" x="20" y="160" width="353" height="44" visible="true" enabled="true" focused="true" accessible="true"/>
        <XCUIElementTypeSwitch type="XCUIElementTypeSwitch" name="WifiToggle" label="Wi-Fi" value="1" x="300" y="220" width="51" height="31" visible="true" enabled="true" accessible="true"/>
        <XCUIElementTypeScrollView type="XCUIElementTypeScrollView" x="0" y="300" width="393" height="200" visible="true" enabled="true">
            <XCUIElementTypeButton type="XCUIElementTypeButton" label="Visible Row" x="10" y="320" width="300" height="40" visible="true" enabled="true" accessible="true"/>
            <XCUIElementTypeButton type="XCUIElementTypeButton" label="Clipped Row" x="10" y="600" width="300" height="40" visible="true" enabled="true" accessible="true"/>
        </XCUIElementTypeScrollView>
    </XCUIElementTypeApplication>"#;
    let (els, bundle) = parse_wda_source_xml(wda_xml, 3.0, 3.0, 1179, 2556).unwrap();
    assert_eq!(bundle, "com.apple.Preferences");
    let btn = els.iter().find(|e| e.label == "Sign In").unwrap();
    assert_eq!(btn.role, "button");
    assert_eq!(btn.bounds.x, 60);
    assert_eq!(btn.bounds.y, 300);
    let pass = els.iter().find(|e| e.resource_id == "PassField").unwrap();
    assert!(pass.password);
    assert_eq!(pass.label, "••••");
    assert!(!pass.full_text.contains("supersecret"));
    let sw = els.iter().find(|e| e.resource_id == "WifiToggle").unwrap();
    assert_eq!(sw.role, "switch");
    assert!(sw.states.iter().any(|s| s == "checked"));
    assert!(els.iter().any(|e| e.label == "Visible Row"));
    assert!(!els.iter().any(|e| e.label == "Clipped Row"));

    // 5. Pure-Rust remoteAXService AXPTranslatorRequest NSKeyedArchiver round-trip
    #[cfg(feature = "ios")]
    {
        use phontrol::ios::rax::{
            AxpObject, AxpRequest, AxpVal, archive_axp_request, map_axp_role, unarchive_axp,
        };
        assert_eq!(map_axp_role(9, 0), "button");
        assert_eq!(map_axp_role(50, 0), "input");
        assert_eq!(map_axp_role(0, 9), "tab");

        let encoded = archive_axp_request(&AxpRequest {
            req_type: 5,
            attribute: 0,
            object: Some(AxpObject {
                pid: 4242,
                id: 99,
                is_app: true,
            }),
            attrs: Some(vec![21, 33, 61]),
        })
        .unwrap();
        let decoded = unarchive_axp(&encoded).unwrap();
        match decoded {
            AxpVal::Dict(m) => {
                assert_eq!(m.get("requestType").and_then(AxpVal::as_i64), Some(5));
                assert_eq!(
                    m.get("translation").and_then(AxpVal::as_object),
                    Some(&AxpObject {
                        pid: 4242,
                        id: 99,
                        is_app: true
                    })
                );
            }
            other => panic!("expected Dict from archived AXPTranslatorRequest, got {other:?}"),
        }
    }
}

#[test]
fn test_v0110_vpn_alias_fallback_shade_and_mirror_parity() {
    use phontrol::conditions::{net_status, parse_android_vpn_status};
    use phontrol::mirror::{
        MirrorBackend, MirrorConfig, read_mjpeg_frames, run_mirror_on_listener_with_backend,
        run_mirror_server_with_backend,
    };
    use phontrol::state::{AliasEntry, load_aliases_with_fallback_dirs, save_aliases};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    // 1. Structured VPN parsing (real Android 15 Surfshark output, disconnected, WireGuard, Tailscale)
    let surfshark_dump = r#"VPNs:
  0: com.surfshark.vpnclient.android
    Active package name: com.surfshark.vpnclient.android
    Active vpn type: 1
    NetworkCapabilities: [ Transports: VPN Capabilities: NOT_METERED&INTERNET TransportInfo: <VpnTransportInfo{type=1, sessionId=United States - Detroit, bypassable=false}> Uids: <{0-99999}> OwnerUid: 10327]
"#;
    let ip_with_tun = "2: wlan0    inet 192.168.1.47/24 scope global wlan0\n54: tun0    inet 10.0.0.2/32 scope global tun0\n58: tun2    inet 10.14.0.2/16 scope global tun2\n";
    let vpn = parse_android_vpn_status(surfshark_dump, ip_with_tun);
    assert!(vpn.active);
    assert_eq!(vpn.pkg.as_deref(), Some("com.surfshark.vpnclient.android"));
    assert_eq!(vpn.session.as_deref(), Some("United States - Detroit"));
    assert_eq!(vpn.region.as_deref(), Some("United States - Detroit"));
    assert_eq!(vpn.interface.as_deref(), Some("tun2"));

    // Disconnected VPN (no active package, no tun)
    let disc = parse_android_vpn_status(
        "VPNs:\n  0: [Legacy VPN]\n    Active package name: [Legacy VPN]\n",
        "2: wlan0    inet 192.168.1.47/24 scope global wlan0\n",
    );
    assert!(!disc.active);
    assert!(disc.pkg.is_none());
    assert!(disc.interface.is_none());

    // Tailscale-only interface without com.tailscale.ipn active VPN should NOT false-positive
    let ts_only = parse_android_vpn_status(
        "",
        "2: wlan0    inet 192.168.1.47/24 scope global wlan0\n10: tailscale0    inet 100.64.0.5/32 scope global tailscale0\n",
    );
    assert!(!ts_only.active);

    // WireGuard/tun VPN without package
    let wg = parse_android_vpn_status("", "9: wg0    inet 10.7.0.2/32 scope global wg0\n");
    assert!(wg.active);
    assert_eq!(wg.interface.as_deref(), Some("wg0"));

    // End-to-end net_status JSON shape with MockAdb
    let mock = MockAdb::new().with_hook(move |args| {
        if args.first().map(String::as_str) == Some("shell") {
            let cmd = args.get(1).map(String::as_str).unwrap_or("");
            if cmd.contains("airplane_mode_on") {
                return Some(Ok(CmdOutput {
                    stdout: "0\n".into(),
                    stderr: String::new(),
                    returncode: 0,
                }));
            }
            if cmd.contains("wifi_on") || cmd.contains("mobile_data") {
                return Some(Ok(CmdOutput {
                    stdout: "1\n".into(),
                    stderr: String::new(),
                    returncode: 0,
                }));
            }
            if cmd.contains("ip -o -f inet addr show") {
                return Some(Ok(CmdOutput {
                    stdout: ip_with_tun.into(),
                    stderr: String::new(),
                    returncode: 0,
                }));
            }
            if cmd.contains("dumpsys vpn_management") {
                return Some(Ok(CmdOutput {
                    stdout: surfshark_dump.into(),
                    stderr: String::new(),
                    returncode: 0,
                }));
            }
        }
        None
    });
    let ns = net_status(&mock, "SER1", 5.0).unwrap();
    assert_eq!(ns["wifi_ip"], "192.168.1.47");
    assert_eq!(ns["vpn_active"], true);
    assert_eq!(ns["vpn_pkg"], "com.surfshark.vpnclient.android");
    assert_eq!(ns["vpn_session"], "United States - Detroit");
    assert_eq!(ns["vpn_region"], "United States - Detroit");
    assert_eq!(ns["vpn_interface"], "tun2");

    // 2. Global aliases.json fallback when custom --state-dir doesn't define the alias
    let tmp_global = tempfile::tempdir().unwrap();
    let tmp_custom = tempfile::tempdir().unwrap();
    let mut global_map = std::collections::BTreeMap::new();
    global_map.insert(
        "shoe".to_string(),
        AliasEntry {
            serial: "SER_GLOBAL".to_string(),
            hardware_serial: "HW_GLOBAL".to_string(),
            device_key: "hw_global".to_string(),
            updated_at: 1.0,
        },
    );
    global_map.insert(
        "shared".to_string(),
        AliasEntry {
            serial: "SER_FROM_GLOBAL".to_string(),
            hardware_serial: String::new(),
            device_key: String::new(),
            updated_at: 1.0,
        },
    );
    save_aliases(tmp_global.path(), &global_map).unwrap();

    let mut custom_map = std::collections::BTreeMap::new();
    custom_map.insert(
        "shared".to_string(),
        AliasEntry {
            serial: "SER_FROM_CUSTOM".to_string(),
            hardware_serial: String::new(),
            device_key: String::new(),
            updated_at: 2.0,
        },
    );
    save_aliases(tmp_custom.path(), &custom_map).unwrap();

    let merged =
        load_aliases_with_fallback_dirs(tmp_custom.path(), &[tmp_global.path().to_path_buf()])
            .unwrap();
    assert_eq!(merged["shoe"].serial, "SER_GLOBAL");
    // Custom state-dir always wins on conflict
    assert_eq!(merged["shared"].serial, "SER_FROM_CUSTOM");

    // 3. Notification shade primitive (Android statusbar + fallback swipe)
    let shade_tmp = tempfile::tempdir().unwrap();
    let shade_store = DeviceStateStore::new(shade_tmp.path().to_path_buf(), "hw_shade").unwrap();
    let dev = ResolvedDevice {
        serial: "SER1".into(),
        hardware_serial: "HW1".into(),
        hardware_id_available: true,
        device_key: "hw_shade".into(),
        endpoint: mock.endpoint().clone(),
    };
    let drv = PhoneDriver::new(&mock, dev.clone(), shade_store.clone());
    let opened = drv.shade(true).unwrap();
    assert_eq!(opened["action"], "open");
    assert_eq!(opened["method"], "statusbar");
    let closed = drv.shade(false).unwrap();
    assert_eq!(closed["action"], "close");
    assert_eq!(closed["method"], "statusbar");
    let cmds: Vec<String> = mock.calls.borrow().iter().map(|a| a.join(" ")).collect();
    assert!(
        cmds.iter()
            .any(|s| s.contains("statusbar") && s.contains("expand-notifications"))
    );
    assert!(
        cmds.iter()
            .any(|s| s.contains("statusbar") && s.contains("collapse"))
    );

    // Fallback swipe when statusbar fails
    let fb_mock = MockAdb::new().with_hook(|args| {
        if args.first().map(String::as_str) == Some("shell")
            && args
                .get(1)
                .is_some_and(|c| c.contains("cmd statusbar expand-notifications"))
        {
            return Some(Ok(CmdOutput {
                stdout: "Unknown command\n".into(),
                stderr: String::new(),
                returncode: 0,
            }));
        }
        None
    });
    let fb_drv = PhoneDriver::new(&fb_mock, dev, shade_store.clone());
    let fb = fb_drv.shade(true).unwrap();
    assert_eq!(fb["method"], "edge_swipe");

    // 4. MJPEG SOI/EOI stream parser & cross-platform MirrorBackend (/tap, /swipe, /key, /type)
    let fake_stream: Vec<u8> = vec![
        0x00, 0x11, // leading noise
        0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9, // frame 1
        0xFF, 0xD8, 0xCC, 0xDD, 0xEE, 0xFF, 0xD9, // frame 2
    ];
    let stop_flag = AtomicBool::new(false);
    let mut parsed_frames = Vec::new();
    let n_frames = read_mjpeg_frames(&fake_stream[..], &stop_flag, |f| parsed_frames.push(f));
    assert_eq!(n_frames, 2);
    assert_eq!(parsed_frames[0], vec![0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9]);
    assert_eq!(
        parsed_frames[1],
        vec![0xFF, 0xD8, 0xCC, 0xDD, 0xEE, 0xFF, 0xD9]
    );

    struct MockIosMirrorBackend {
        actions: Arc<Mutex<Vec<String>>>,
    }
    impl MirrorBackend for MockIosMirrorBackend {
        fn serial(&self) -> &str {
            "IOS-UDID-TEST"
        }
        fn platform(&self) -> &str {
            "ios"
        }
        fn capture_frame(&self) -> phontrol::errors::Result<image::DynamicImage> {
            Ok(image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                200,
                400,
                image::Rgb([40, 80, 120]),
            )))
        }
        fn current_app_pkg(&self) -> Option<String> {
            Some("com.apple.Preferences".into())
        }
        fn tap(&self, x: i32, y: i32) -> phontrol::errors::Result<()> {
            self.actions.lock().unwrap().push(format!("tap:{x},{y}"));
            Ok(())
        }
        fn swipe(
            &self,
            x1: i32,
            y1: i32,
            x2: i32,
            y2: i32,
            duration_ms: u32,
        ) -> phontrol::errors::Result<()> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("swipe:{x1},{y1}->{x2},{y2}@{duration_ms}"));
            Ok(())
        }
        fn key(&self, key: &str) -> phontrol::errors::Result<()> {
            self.actions.lock().unwrap().push(format!("key:{key}"));
            Ok(())
        }
        fn type_text(&self, text: &str, enter: bool) -> phontrol::errors::Result<()> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("type:{text}:{enter}"));
            Ok(())
        }
    }

    // fps=31 rejected, fps=30 accepted
    let bad_fps = run_mirror_server_with_backend(
        MockIosMirrorBackend {
            actions: Arc::new(Mutex::new(Vec::new())),
        },
        shade_store.clone(),
        MirrorConfig {
            bind: "127.0.0.1".into(),
            port: 0,
            fps: 31,
            max_dim: 400,
            quality: 75,
            grid: false,
            grid_step: 200,
            interactive: true,
            allow_remote: false,
            duration_sec: Some(0.1),
            emit_ready_json: false,
        },
    );
    assert_eq!(bad_fps.unwrap_err().code, "invalid_fps");

    let actions = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mirror_store = shade_store.clone();
    let actions_c = actions.clone();
    let handle = std::thread::spawn(move || {
        run_mirror_on_listener_with_backend(
            MockIosMirrorBackend { actions: actions_c },
            mirror_store,
            MirrorConfig {
                bind: "127.0.0.1".into(),
                port: 0,
                fps: 30,
                max_dim: 400,
                quality: 75,
                grid: false,
                grid_step: 200,
                interactive: true,
                allow_remote: false,
                duration_sec: Some(5.0),
                emit_ready_json: false,
            },
            listener,
            Some(tx),
        )
    });

    let (port, token) = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));

    let http_req = |method: &str, path: &str, tok: Option<&str>, body: &str| -> String {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        if let Some(t) = tok {
            req.push_str(&format!("X-Phontrol-Token: {t}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };

    let state_resp = http_req("GET", "/state.json", None, "");
    assert!(state_resp.contains("200 OK"), "{state_resp}");
    assert!(state_resp.contains(r#""platform":"ios""#), "{state_resp}");
    assert!(state_resp.contains(r#""transport":"poll""#), "{state_resp}");
    assert!(state_resp.contains(r#""seq":"#), "{state_resp}");

    let html_resp = http_req("GET", "/", None, "");
    assert!(html_resp.contains("200 OK"));
    assert!(html_resp.contains("overflow: hidden"));
    assert!(html_resp.contains("reconnectStream"));
    assert!(html_resp.contains("'/stream?t=' + Date.now()"));
    assert!(html_resp.contains("addEventListener('wheel'"));
    assert!(html_resp.contains("id=\"typeForm\""));

    // Stream disconnect reaping (CLOSE_WAIT prevention) & zero-503 oldest-client eviction
    let open_stream = |idx: usize| -> TcpStream {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let req = format!(
            "GET /stream?t={idx} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut hdr = [0u8; 128];
        let n = s.read(&mut hdr).unwrap();
        let head = String::from_utf8_lossy(&hdr[..n]);
        assert!(head.contains("200 OK"), "stream {idx} failed: {head}");
        s
    };

    // 1. Open and immediately drop 3 streams -> must be reaped quickly (active_streams == 0)
    for i in 0..3 {
        let s = open_stream(i);
        drop(s);
    }
    std::thread::sleep(std::time::Duration::from_millis(260));
    let st_after_drop = http_req("GET", "/state.json", None, "");
    assert!(
        st_after_drop.contains(r#""active_streams":0"#),
        "expected closed streams reaped, got: {st_after_drop}"
    );

    // 2. Open 14 concurrent streams (> cap of 12) -> oldest evicted cleanly, zero 503s!
    let mut held: Vec<TcpStream> = Vec::new();
    for i in 10..24 {
        held.push(open_stream(i));
    }
    drop(held);

    // 3. GET /frame.jpg returns X-Frame-Seq + JPEG; POST /privacy blanks frames & /state.json
    let http_req_bytes = |method: &str, path: &str, tok: Option<&str>, body: &str| -> Vec<u8> {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        if let Some(t) = tok {
            req.push_str(&format!("X-Phontrol-Token: {t}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        out
    };

    let live_frame_resp = http_req_bytes("GET", "/frame.jpg", None, "");
    let live_hdr_end = live_frame_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap();
    let live_hdr = String::from_utf8_lossy(&live_frame_resp[..live_hdr_end]);
    assert!(live_hdr.contains("200 OK"), "{live_hdr}");
    assert!(live_hdr.contains("X-Frame-Seq:"), "{live_hdr}");
    assert!(!live_hdr.contains("X-Privacy-Blanked"), "{live_hdr}");
    let live_body = &live_frame_resp[live_hdr_end + 4..];
    assert!(live_body.starts_with(&[0xFF, 0xD8]));

    // Unauthorized privacy toggle rejected
    let unauth_priv = http_req(
        "POST",
        "/privacy",
        Some("wrong"),
        r#"{"blank":true,"label":"OTP"}"#,
    );
    assert!(unauth_priv.contains("403 Forbidden"), "{unauth_priv}");

    // Authorized native (no Origin header) privacy blanking
    let priv_on = http_req(
        "POST",
        "/privacy",
        Some(&token),
        r#"{"blank":true,"label":"Entering 2FA"}"#,
    );
    assert!(priv_on.contains("200 OK"), "{priv_on}");
    assert!(priv_on.contains(r#""privacy_blank":true"#), "{priv_on}");
    assert!(
        priv_on.contains(r#""privacy_label":"Entering 2FA""#),
        "{priv_on}"
    );

    let blank_frame_resp = http_req_bytes("GET", "/frame.jpg", None, "");
    let blank_hdr_end = blank_frame_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap();
    let blank_hdr = String::from_utf8_lossy(&blank_frame_resp[..blank_hdr_end]);
    assert!(blank_hdr.contains("X-Frame-Seq:"), "{blank_hdr}");
    assert!(blank_hdr.contains("X-Privacy-Blanked: 1"), "{blank_hdr}");
    let blank_body = &blank_frame_resp[blank_hdr_end + 4..];
    assert!(blank_body.starts_with(&[0xFF, 0xD8]));
    assert_ne!(blank_body, live_body);

    let st_priv = http_req("GET", "/state.json", None, "");
    assert!(st_priv.contains(r#""privacy_blank":true"#), "{st_priv}");
    assert!(
        st_priv.contains(r#""privacy_label":"Entering 2FA""#),
        "{st_priv}"
    );
    assert!(st_priv.contains(r#""refs":[]"#), "{st_priv}");
    assert!(st_priv.contains(r#""events":[]"#), "{st_priv}");

    // Unblank restores live frames cleanly
    let priv_off = http_req("POST", "/privacy", Some(&token), r#"{"blank":false}"#);
    assert!(priv_off.contains("200 OK"), "{priv_off}");
    assert!(priv_off.contains(r#""privacy_blank":false"#), "{priv_off}");
    let restored_resp = http_req_bytes("GET", "/frame.jpg", None, "");
    let restored_hdr = String::from_utf8_lossy(
        &restored_resp[..restored_resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap()],
    );
    assert!(
        !restored_hdr.contains("X-Privacy-Blanked"),
        "{restored_hdr}"
    );

    // Unauthorized swipe rejected
    let unauth = http_req(
        "POST",
        "/swipe",
        Some("wrong"),
        r#"{"x1":10,"y1":10,"x2":50,"y2":50}"#,
    );
    assert!(unauth.contains("403 Forbidden"), "{unauth}");

    // Out-of-bounds swipe rejected
    let oob = http_req(
        "POST",
        "/swipe",
        Some(&token),
        r#"{"x1":10,"y1":10,"x2":999,"y2":50}"#,
    );
    assert!(oob.contains("400 Bad Request"), "{oob}");

    // Authorized /tap, /swipe, /key, /type all work on iOS backend
    let tap_resp = http_req("POST", "/tap", Some(&token), r#"{"x":20,"y":30}"#);
    assert!(tap_resp.contains("200 OK"), "tap failed: {tap_resp}");
    let swipe_resp = http_req(
        "POST",
        "/swipe",
        Some(&token),
        r#"{"x1":10,"y1":20,"x2":100,"y2":200,"duration_ms":180}"#,
    );
    assert!(swipe_resp.contains("200 OK"), "swipe failed: {swipe_resp}");
    let key_resp = http_req("POST", "/key", Some(&token), r#"{"key":"home"}"#);
    assert!(key_resp.contains("200 OK"), "key failed: {key_resp}");
    let type_resp = http_req(
        "POST",
        "/type",
        Some(&token),
        r#"{"text":"hi","enter":true}"#,
    );
    assert!(type_resp.contains("200 OK"), "type failed: {type_resp}");

    let report = handle.join().unwrap().unwrap();
    assert_eq!(report["platform"], "ios");
    assert!(report["frames_captured"].as_u64().unwrap_or(0) >= 1);
    let recorded = actions.lock().unwrap().clone();
    assert!(recorded.contains(&"tap:20,30".to_string()));
    assert!(recorded.contains(&"swipe:10,20->100,200@180".to_string()));
    assert!(recorded.contains(&"key:home".to_string()));
    assert!(recorded.contains(&"type:hi:true".to_string()));

    // 5. `phontrol share --component <pkg/.Activity>` validation & `-n` dispatch
    use phontrol::intents::{share_content_with_component, validate_component_name};
    assert_eq!(
        validate_component_name("com.twitter.android/.ComposerActivity").unwrap(),
        ("com.twitter.android", ".ComposerActivity")
    );
    assert_eq!(
        validate_component_name("com.twitter.android/com.twitter.composer.ComposerActivity$Inner")
            .unwrap(),
        (
            "com.twitter.android",
            "com.twitter.composer.ComposerActivity$Inner"
        )
    );
    assert!(validate_component_name("com.twitter.android").is_err());
    assert!(validate_component_name("com.twitter.android/a/b").is_err());
    assert!(validate_component_name("com.twitter.android/..bad").is_err());
    assert!(validate_component_name("com.twitter.android/;rm").is_err());

    let share_mock = MockAdb::new();
    let res = share_content_with_component(
        &share_mock,
        "SER1",
        None,
        Some("Hello X"),
        None,
        Some("com.twitter.android/.ComposerActivity"),
        None,
        None,
        true,
        6.0,
        15.0,
    )
    .unwrap();
    assert_eq!(res["to_package"], "com.twitter.android");
    assert_eq!(res["component"], "com.twitter.android/.ComposerActivity");
    let share_cmds: Vec<String> = share_mock
        .calls
        .borrow()
        .iter()
        .map(|a| a.join(" "))
        .collect();
    assert!(share_cmds.iter().any(|c| c.contains("-n")
        && c.contains("com.twitter.android/.ComposerActivity")
        && !c.contains(" -p ")));

    let conflict = share_content_with_component(
        &share_mock,
        "SER1",
        None,
        Some("Hello"),
        Some("com.other.app"),
        Some("com.twitter.android/.ComposerActivity"),
        None,
        None,
        true,
        6.0,
        15.0,
    )
    .unwrap_err();
    assert_eq!(conflict.code, "conflicting_share_target");
}
